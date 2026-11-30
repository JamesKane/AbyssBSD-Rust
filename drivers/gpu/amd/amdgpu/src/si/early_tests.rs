// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The setup before power management against the machine's early log
//! (`SMCEARLY` lines; only the third capture, in `AMDGPU_SI_CAPTURE_DIR`,
//! has them): what the firmware left, and the golden settings' writes in
//! lockstep. The microcode uploads were left out of the log.

use core::cell::{Cell, RefCell};

use std::collections::BTreeMap;
use std::string::String;
use std::vec::Vec;

use super::firmware;
use super::golden;
use super::memory_engine::{self, Outcome};
use super::survey::{self, Engines};
use crate::regs::Window;

const BUSES: [u8; 2] = [2, 6];
const INTERRUPT_CONTROL: u32 = 0xf86;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Line {
    Mark(String),
    Read(u32, u32),
    Write(u32, u32),
    /// The other kinds: indirect, port and configuration space.
    Other,
}

/// One GPU's early lines in order, or `None` for a capture without them.
pub(super) fn early(bus: u8) -> Option<Vec<(u32, Line)>> {
    let dir = std::env::var("AMDGPU_SI_CAPTURE_DIR").ok()?;
    let text = std::fs::read_to_string(std::format!("{dir}/si-smclog-load.txt")).unwrap();
    let mut all: Vec<(u32, Vec<&str>)> = text
        .lines()
        .filter_map(|l| {
            let words: Vec<&str> = l[l.find("SMCEARLY ")?..].split_whitespace().collect();
            Some((words[1].parse().unwrap(), words))
        })
        .collect();
    if all.is_empty() {
        return None;
    }
    all.sort_by_key(|l| l.0);
    for (expected, line) in (1..).zip(&all) {
        assert_eq!(line.0, expected, "a gap in the early log");
    }
    let mut out: Vec<(u32, Line)> = Vec::new();
    for (seq, words) in all {
        if words[2].parse::<u8>() != Ok(bus) {
            continue;
        }
        // The last word places the line among the other log's.
        let words = &words[..words.len() - 1];
        let hex = |i: usize| u32::from_str_radix(words[i], 16).unwrap();
        out.push((
            seq,
            match words[3] {
                "mark" => Line::Mark(words[4..].join(" ")),
                "r" => Line::Read(hex(4), hex(5)),
                "w" => Line::Write(hex(4), hex(5)),
                "x" => {
                    let repeats: usize = words[4].parse().unwrap();
                    let last = out
                        .iter()
                        .rev()
                        .find(|(_, l)| !matches!(l, Line::Mark(_)))
                        .unwrap()
                        .1
                        .clone();
                    out.extend(core::iter::repeat_n((seq, last), repeats));
                    continue;
                }
                _ => Line::Other,
            },
        ));
    }
    Some(out)
}

fn after_mark(lines: &[(u32, Line)], mark: &str) -> usize {
    1 + lines
        .iter()
        .position(|(_, l)| matches!(l, Line::Mark(m) if m == mark))
        .unwrap_or_else(|| panic!("no mark {mark}"))
}

/// The registers of the GPU on `bus` as the firmware left them, where the
/// capture read them then: empty for a capture without an early log.
pub(super) fn firmware_state(bus: u8) -> BTreeMap<u32, u32> {
    let Some(lines) = early(bus) else {
        return BTreeMap::new();
    };
    let from = after_mark(&lines, "firmware state begin");
    let to = after_mark(&lines, "firmware state end");
    let mut state = BTreeMap::new();
    for (_, line) in &lines[from..to] {
        if let Line::Read(register, value) = line {
            state.entry(*register).or_insert(*value);
        }
    }
    // `IH_CNTL` is not in the snapshot: the interrupt block's first read of
    // it, nothing having written it before.
    let ih = after_mark(&lines, "si_ih_hw_init");
    assert!(
        !lines[..ih]
            .iter()
            .any(|(_, l)| matches!(l, Line::Write(INTERRUPT_CONTROL, _)))
    );
    let first = lines[ih..].iter().find_map(|(_, l)| match l {
        Line::Read(INTERRUPT_CONTROL, value) => Some(*value),
        _ => None,
    });
    state.insert(INTERRUPT_CONTROL, first.unwrap());
    state
}

/// What `drmn`'s preview of the golden settings would show on the GPU on
/// `bus` as the firmware left it, from the values the reference's own writes
/// read first: `None` for a capture without an early log.
pub(super) fn golden_preview(bus: u8) -> Option<Vec<golden::Difference>> {
    let lines = early(bus)?;
    let mut first = BTreeMap::new();
    for (_, line) in &lines[after_mark(&lines, "common hw init")..] {
        if let Line::Read(register, value) = line {
            first.entry(*register).or_insert(*value);
        }
    }
    Some(golden::preview(&Held(first), golden::tahiti()).0)
}

/// Registers that hold what was captured; a write fails the test.
struct Held(BTreeMap<u32, u32>);

impl Window for Held {
    fn read32(&self, offset: usize) -> u32 {
        self.0[&u32::try_from(offset / 4).unwrap()]
    }
    fn write32(&self, offset: usize, _: u32) {
        panic!("a write to {offset:#x}");
    }
}

/// The first value read from `register` between two marks.
fn read_between(lines: &[(u32, Line)], from: &str, to: &str, register: u32) -> u32 {
    let (a, b) = (after_mark(lines, from), after_mark(lines, to));
    lines[a..b]
        .iter()
        .find_map(|(_, l)| match l {
            Line::Read(r, v) if *r == register => Some(*v),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{register:#x} not read after {from}"))
}

#[test]
fn the_firmware_leaves_the_memory_engine_stopped_and_untrained() {
    for bus in BUSES {
        let Some(lines) = early(bus) else {
            return;
        };
        let state = |r| read_between(&lines, "firmware state begin", "firmware state end", r);
        let engines =
            Engines::from_registers(state(0xa32), state(0xa3a), state(0x30c0), state(0xf80))
                .unwrap();
        assert_eq!(
            engines,
            Engines {
                memory: false,
                memory_trained: false,
                run_list: false,
                interrupt_ring: false,
            },
            "bus {bus}"
        );
        // The reference then loads the engine's firmware, and both
        // channels report their training done.
        let from = after_mark(&lines, "memory controller microcode end");
        let trained = lines[from..].iter().any(|(_, l)| {
            matches!(l, Line::Read(0xa3a, v)
                if Engines::from_registers(1, *v, 0, 0).unwrap().memory_trained)
        });
        assert!(trained, "bus {bus}");
        // One clock gating setting the firmware had already made.
        let made = golden::tahiti().find(|e| e.register == 0x2698).unwrap();
        assert_eq!(state(0x2698), made.set, "bus {bus}");
    }
}

/// The log's lines from a point, consumed in order.
pub(super) struct Replay<'a> {
    lines: &'a [(u32, Line)],
    at: Cell<usize>,
}

impl<'a> Replay<'a> {
    /// From the line after `mark`.
    pub(super) fn after(lines: &'a [(u32, Line)], mark: &str) -> Self {
        Self {
            lines,
            at: Cell::new(after_mark(lines, mark)),
        }
    }

    /// The next access; marks are passed over.
    fn next(&self) -> &(u32, Line) {
        loop {
            let at = self.at.get();
            self.at.set(at + 1);
            if !matches!(self.lines[at].1, Line::Mark(_)) {
                return &self.lines[at];
            }
        }
    }

    pub(super) fn peek(&self) -> &Line {
        let at = self.at.get();
        &self.lines[at..]
            .iter()
            .find(|(_, l)| !matches!(l, Line::Mark(_)))
            .unwrap()
            .1
    }
}

impl Window for Replay<'_> {
    fn read32(&self, offset: usize) -> u32 {
        let register = u32::try_from(offset / 4).unwrap();
        match self.next() {
            (_, Line::Read(r, v)) if *r == register => *v,
            (seq, other) => panic!("early line {seq}: read {register:#x}, not {other:x?}"),
        }
    }

    fn write32(&self, offset: usize, value: u32) {
        let ours = Line::Write(u32::try_from(offset / 4).unwrap(), value);
        let (seq, theirs) = self.next();
        assert_eq!(&ours, theirs, "early line {seq}");
    }
}

#[test]
fn the_golden_settings_replay_the_machine() {
    for bus in BUSES {
        let Some(lines) = early(bus) else {
            return;
        };
        let replay = Replay {
            lines: &lines,
            at: Cell::new(after_mark(&lines, "common hw init")),
        };
        // The first thing the reference's common setup writes.
        golden::apply(&replay, golden::tahiti());
    }
}

/// What the power management replay is told because its trace did not log
/// it: the chip's revision, and that the clock pins leave the timers on the
/// BIOS's reference clock.
#[test]
fn the_replays_assumed_revision_and_timer_clock_are_the_machines() {
    for bus in BUSES {
        let state = firmware_state(bus);
        if state.is_empty() {
            return;
        }
        assert_eq!(
            survey::revision(state[&survey::REVISION_STRAP]),
            1,
            "bus {bus}"
        );
        // Any reference: it comes back as it is.
        assert_eq!(
            super::state::timer_clock(&Held(state), 2_700),
            2_700,
            "bus {bus}"
        );
    }
}

/// The memory engine's loader against the log, in lockstep. The microcode's
/// words were left out of the log: they are checked against a sum of the
/// file's words made apart from this code's reading of it.
#[test]
fn loading_the_memory_engine_replays_the_machine() {
    let Ok(files) = std::env::var("AMDGPU_SI_FIRMWARE_DIR") else {
        return;
    };
    let file = std::fs::read(std::format!("{files}/{}", firmware::file::MC)).unwrap();
    for bus in BUSES {
        let Some(lines) = early(bus) else {
            return;
        };
        // The kind of memory, which the reference read earlier to choose the
        // file: the value at its snapshot.
        let loader = Loader::at_the_load(&lines, firmware_state(bus)[&0xa80]);
        let parsed = firmware::MemoryController::parse(&file).unwrap();
        let delay = |_| {};
        assert_eq!(
            memory_engine::load(&loader, &delay, &parsed),
            Ok(Outcome::Loaded),
            "bus {bus}"
        );
        assert_eq!(checksum(&loader.program.borrow()), PROGRAM_SUM, "bus {bus}");
        // The next thing the reference did was the memory block's address
        // translation setup, not another read of the training.
        let next = loader.peek();
        assert!(
            matches!(next, Line::Write(0x819, _)),
            "bus {bus}: after the load, {next:x?}"
        );
    }
}

/// `tahiti_mc.bin`'s microcode as a sum that a changed, lost or moved word
/// changes: for each word `w`, `a += w` and `b += a`, modulo 2^32. The
/// expected value was made with `od` from the file's bytes, at the offset
/// (`0x220`) and length (`0x7a00`) its header gives.
const PROGRAM_SUM: (usize, u32, u32) = (7808, 1_535_629_486, 4_281_167_755);

fn checksum(words: &[u32]) -> (usize, u32, u32) {
    let (a, b) = words.iter().fold((0u32, 0u32), |(a, b), w| {
        let a = a.wrapping_add(*w);
        (a, b.wrapping_add(a))
    });
    (words.len(), a, b)
}

/// The loader's registers: the log, but for the program port, whose writes
/// the log left out, and the memory's kind.
pub(super) struct Loader<'a> {
    replay: Replay<'a>,
    memory_kind: u32,
    program: RefCell<Vec<u32>>,
}

impl<'a> Loader<'a> {
    /// At the engine's control read that starts the load, with the memory's
    /// kind the reference read earlier.
    pub(super) fn at_the_load(lines: &'a [(u32, Line)], memory_kind: u32) -> Self {
        let from = after_mark(lines, "gmc_v6_0_hw_init");
        let at = from
            + lines[from..]
                .iter()
                .position(|(_, l)| matches!(l, Line::Read(0xa32, _)))
                .unwrap();
        Self {
            replay: Replay {
                lines,
                at: Cell::new(at),
            },
            memory_kind,
            program: RefCell::default(),
        }
    }

    /// The log's next access.
    pub(super) fn peek(&self) -> &Line {
        self.replay.peek()
    }
}

impl Window for Loader<'_> {
    fn read32(&self, offset: usize) -> u32 {
        if offset == 0xa80 * 4 {
            return self.memory_kind;
        }
        self.replay.read32(offset)
    }

    fn write32(&self, offset: usize, value: u32) {
        if offset == 0xa33 * 4 {
            self.program.borrow_mut().push(value);
            return;
        }
        self.replay.write32(offset, value);
    }
}
