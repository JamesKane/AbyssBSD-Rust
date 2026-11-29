// SPDX-License-Identifier: MIT
// Copyright 2014 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The memory controller's own engine: loading its firmware and waiting for
//! it to train the memory (`gmc_v6_0_mc_load_microcode`). The Mac Pro's
//! firmware leaves the engine stopped, and the reference loads it before
//! power management, as the `radeon` driver does from inside power
//! management's setup (`si_dpm_setup_asic`).
//!
//! Loading resets the engine and has it train the memory again. Nothing
//! undoes that, so everything that can refuse does so before the first
//! write. The firmware file's reading is [`super::firmware::MemoryController`].

use super::firmware::MemoryController;
use super::survey::{MEMORY_ENGINE, MEMORY_TRAINING};
use crate::regs::Window;

/// Dword indices.
mod reg {
    /// `MC_SEQ_MISC0`: the memory's kind in its top byte.
    pub(super) const MEMORY_MISC: u32 = 0xa80;
    /// `MC_SEQ_SUP_PGM`: the engine's program, a word at a time.
    pub(super) const PROGRAM: u32 = 0xa33;
    /// `MC_SEQ_IO_DEBUG_INDEX` and `_DATA`.
    pub(super) const DEBUG_INDEX: u32 = 0xa91;
    pub(super) const DEBUG_DATA: u32 = 0xa92;
}

/// [`MEMORY_ENGINE`]'s bit that says it runs.
const RUNNING: u32 = 1 << 0;
/// What is written to [`MEMORY_ENGINE`]: to reset the engine and let its
/// program be written, then to start it.
const RESET_THEN_WRITABLE: [u32; 2] = [0x08, 0x10];
const RESET_THEN_RUN: [u32; 3] = [0x08, 0x04, 0x01];
/// [`MEMORY_TRAINING`]'s bits: each channel's training done.
const TRAINED: [u32; 2] = [1 << 30, 1 << 31];
/// The top byte of [`reg::MEMORY_MISC`] for memory that takes another file
/// (`si58_mc.bin`).
const OTHER_MEMORY: u32 = 0x58;
/// How long the reference waits for each channel, in microseconds.
const TIMEOUT_US: u32 = 100_000;

/// Why the engine is not to be relied on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The memory takes another firmware file, which nothing here loads.
    /// Nothing was written.
    OtherMemory,
    /// The registers read all ones: no answer. Nothing was written.
    Silent,
    /// The engine runs, loaded by someone else, but a channel's training is
    /// not done. Nothing was written.
    RunningUntrained(u32),
    /// Loaded and started, but a channel never said its training was done:
    /// the training register's last value. (The reference does not look.)
    Training(u32),
}

/// What [`load`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It ran already, trained; as the reference does, nothing was loaded.
    AlreadyRunning,
    /// Loaded, started, and both channels trained.
    Loaded,
}

fn trained(training: u32) -> bool {
    TRAINED.iter().all(|bit| training & bit != 0)
}

/// What [`load`] would find the engine doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// It runs, its training done: nothing to load.
    Running,
    /// To be loaded.
    Stopped,
}

/// Everything [`load`] refuses before it writes. Reads only.
///
/// # Errors
///
/// [`Error::Silent`], [`Error::OtherMemory`] or [`Error::RunningUntrained`].
pub fn check(registers: &dyn Window) -> Result<Engine, Error> {
    let read = |r: u32| registers.read32(r as usize * 4);
    let kind = read(reg::MEMORY_MISC);
    if kind == u32::MAX {
        return Err(Error::Silent);
    }
    if kind >> 24 == OTHER_MEMORY {
        return Err(Error::OtherMemory);
    }
    let engine = read(MEMORY_ENGINE);
    if engine == u32::MAX {
        return Err(Error::Silent);
    }
    if engine & RUNNING == 0 {
        return Ok(Engine::Stopped);
    }
    let training = read(MEMORY_TRAINING);
    if training != u32::MAX && trained(training) {
        Ok(Engine::Running)
    } else {
        Err(Error::RunningUntrained(training))
    }
}

/// Loads `firmware` into the engine unless it runs already, and waits for
/// the memory to be trained.
///
/// # Errors
///
/// [`Error`].
pub fn load(
    registers: &dyn Window,
    delay_us: &dyn Fn(u64),
    firmware: &MemoryController<'_>,
) -> Result<Outcome, Error> {
    let read = |r: u32| registers.read32(r as usize * 4);
    let write = |r: u32, v: u32| registers.write32(r as usize * 4, v);

    if check(registers)? == Engine::Running {
        return Ok(Outcome::AlreadyRunning);
    }

    for value in RESET_THEN_WRITABLE {
        write(MEMORY_ENGINE, value);
    }
    for (index, value) in firmware.settings() {
        write(reg::DEBUG_INDEX, index);
        write(reg::DEBUG_DATA, value);
    }
    for word in firmware.image.words() {
        write(reg::PROGRAM, word);
    }
    for value in RESET_THEN_RUN {
        write(MEMORY_ENGINE, value);
    }
    // One channel, then the other.
    for done in TRAINED {
        let mut training = read(MEMORY_TRAINING);
        for _ in 0..TIMEOUT_US {
            if training & done != 0 {
                break;
            }
            delay_us(1);
            training = read(MEMORY_TRAINING);
        }
        if training == u32::MAX || training & done == 0 {
            return Err(Error::Training(training));
        }
    }
    Ok(Outcome::Loaded)
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};

    use std::boxed::Box;
    use std::vec::Vec;

    use super::*;

    /// The engine's registers: what they read, and the writes in order.
    struct Engine {
        kind: u32,
        control: u32,
        /// What the training register reads, one value for each read; the
        /// last one stays.
        training: &'static [u32],
        reads: Cell<usize>,
        writes: RefCell<Vec<(u32, u32)>>,
    }

    impl Engine {
        fn new(control: u32, training: &'static [u32]) -> Self {
            Self {
                kind: 0x5000_66aa,
                control,
                training,
                reads: Cell::new(0),
                writes: RefCell::default(),
            }
        }
    }

    impl Window for Engine {
        fn read32(&self, offset: usize) -> u32 {
            match u32::try_from(offset / 4).unwrap() {
                reg::MEMORY_MISC => self.kind,
                MEMORY_ENGINE => self.control,
                MEMORY_TRAINING => {
                    let at = self.reads.replace(self.reads.get() + 1);
                    self.training[at.min(self.training.len() - 1)]
                }
                other => panic!("read {other:#x}"),
            }
        }
        fn write32(&self, offset: usize, value: u32) {
            let register = u32::try_from(offset / 4).unwrap();
            self.writes.borrow_mut().push((register, value));
        }
    }

    /// A file with two settings and three words.
    fn file() -> Vec<u8> {
        let words = [0x1111_1111u32, 0x2222_2222, 0x3333_3333];
        let settings = [(7u32, 70u32), (8, 80)];
        let header = 0x28;
        let settings_at = header;
        let code_at = settings_at + 16;
        let size = code_at + 12;
        let mut f = Vec::new();
        let word = |f: &mut Vec<u8>, v: u32| f.extend_from_slice(&v.to_le_bytes());
        word(&mut f, size);
        word(&mut f, header);
        // Header version 1.0, then the block's version 6.0.
        word(&mut f, 1);
        word(&mut f, 6);
        word(&mut f, 0xabc);
        word(&mut f, 12);
        word(&mut f, code_at);
        word(&mut f, 0);
        word(&mut f, 16);
        word(&mut f, settings_at);
        for (index, value) in settings {
            word(&mut f, index);
            word(&mut f, value);
        }
        for w in words {
            word(&mut f, w);
        }
        f
    }

    fn run(engine: &Engine) -> (Result<Outcome, Error>, u32) {
        let file = file();
        let firmware = MemoryController::parse(&file).unwrap();
        let waited = Cell::new(0u32);
        let delay = |us| waited.set(waited.get() + u32::try_from(us).unwrap());
        (load(engine, &delay, &firmware), waited.get())
    }

    #[test]
    fn a_stopped_engine_is_loaded_in_order_and_waited_for() {
        // The first channel is done at the third read, the second two later.
        let engine = Engine::new(0, &[0xe0, 0xe0, 0x4000_00e0, 0x4000_00e0, 0xc000_00e0]);
        let (outcome, waited) = run(&engine);
        assert_eq!(outcome, Ok(Outcome::Loaded));
        assert_eq!(waited, 3);
        let expected = [
            (MEMORY_ENGINE, 0x08),
            (MEMORY_ENGINE, 0x10),
            (reg::DEBUG_INDEX, 7),
            (reg::DEBUG_DATA, 70),
            (reg::DEBUG_INDEX, 8),
            (reg::DEBUG_DATA, 80),
            (reg::PROGRAM, 0x1111_1111),
            (reg::PROGRAM, 0x2222_2222),
            (reg::PROGRAM, 0x3333_3333),
            (MEMORY_ENGINE, 0x08),
            (MEMORY_ENGINE, 0x04),
            (MEMORY_ENGINE, 0x01),
        ];
        assert_eq!(*engine.writes.borrow(), expected);
    }

    #[test]
    fn a_running_engine_is_left_alone() {
        let engine = Engine::new(1, &[0xc000_00e0]);
        assert_eq!(run(&engine).0, Ok(Outcome::AlreadyRunning));
        assert_eq!(*engine.writes.borrow(), []);
        let engine = Engine::new(1, &[0x4000_00e0]);
        assert_eq!(run(&engine).0, Err(Error::RunningUntrained(0x4000_00e0)));
        assert_eq!(*engine.writes.borrow(), []);
    }

    #[test]
    fn other_memory_or_no_answer_writes_nothing() {
        let mut engine = Engine::new(0, &[0]);
        engine.kind = 0x5800_0000;
        assert_eq!(run(&engine).0, Err(Error::OtherMemory));
        engine.kind = u32::MAX;
        assert_eq!(run(&engine).0, Err(Error::Silent));
        assert_eq!(*engine.writes.borrow(), []);
        let engine = Engine::new(u32::MAX, &[0]);
        assert_eq!(run(&engine).0, Err(Error::Silent));
        assert_eq!(*engine.writes.borrow(), []);
    }

    #[test]
    fn training_that_never_ends_is_an_error() {
        // Never either channel, only the first, and no answer.
        for (last, waited_at_least) in [
            (&[0xe0u32][..], TIMEOUT_US),
            (&[0x4000_00e0], TIMEOUT_US),
            (&[u32::MAX], 0),
        ] {
            let engine = Engine::new(0, Box::leak(last.to_vec().into_boxed_slice()));
            let (outcome, waited) = run(&engine);
            assert_eq!(outcome, Err(Error::Training(last[0])));
            assert!(
                waited >= waited_at_least && waited <= TIMEOUT_US,
                "{waited}"
            );
        }
    }
}
