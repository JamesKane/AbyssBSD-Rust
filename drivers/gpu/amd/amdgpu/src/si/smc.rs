// SPDX-License-Identifier: MIT
// Copyright 2011 Advanced Micro Devices, Inc.
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2015 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The GPU's system management controller (not the Mac's, which `asmc`
//! drives): a microcontroller inside the GPU that switches its clocks and
//! voltages among the levels the driver gives it. The driver loads its
//! firmware into its memory through an index and data register pair, starts
//! it, and then asks it for things by message.
//!
//! [`Controller`] is the only thing that touches that register pair, and what
//! changes it takes `&mut self`, so two paths cannot interleave an index and
//! its data (the reference uses a lock).
//!
//! Where this differs from the reference:
//! - an access must lie wholly inside the controller's memory (the
//!   reference's check lets the last word start one byte too late);
//! - the firmware header's table addresses are checked before use.

use super::firmware;
use crate::regs::Window;

/// Byte offsets of the registers.
pub mod reg {
    pub const INDEX: usize = 0x80 * 4;
    pub const DATA: usize = 0x81 * 4;
    pub const ACCESS_CNTL: usize = 0x8a * 4;
    pub const MESSAGE: usize = 0x8b * 4;
    pub const RESPONSE: usize = 0x8c * 4;
    /// A message's argument (`SMC_SCRATCH0`).
    pub const ARGUMENT: usize = 0x221 * 4;
    /// Read before a reset, as the reference does.
    pub const CB_CGTT_SCLK_CTRL: usize = 0x2698 * 4;
}

/// The controller's own control registers, reached through the index pair.
pub mod indirect {
    pub const RESET_CNTL: u32 = 0x8000_0000;
    pub const CLOCK_CNTL: u32 = 0x8000_0004;
}

/// [`reg::ACCESS_CNTL`]: the index advances after each data access.
const AUTO_INCREMENT: u32 = 1 << 0;
/// [`indirect::RESET_CNTL`]: held in reset.
pub const IN_RESET: u32 = 1 << 0;
/// [`indirect::CLOCK_CNTL`]: its clock is gated off.
pub const CLOCK_DISABLE: u32 = 1 << 0;
/// [`indirect::CLOCK_CNTL`]: it is executing.
pub const EXECUTING: u32 = 1 << 24;

/// The microseconds a message is waited for.
const TIMEOUT_US: u32 = 100_000;

/// The instruction at address 0 that jumps into the firmware.
const JUMP_ON_START: [u8; 4] = [0x0e, 0x00, 0x40, 0x40];

/// What the driver asks of the controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    Halt = 0x10,
    Resume = 0x11,
    EnableThermalInterrupt = 0x16,
    SwitchToSoftwareState = 0x20,
    SwitchToInitialState = 0x40,
    NoForcedLevel = 0x41,
    EnableActivityAccounting = 0x53,
    DisableActivityAccounting = 0x54,
    PowerClampingActive = 0x59,
    PowerClampingInactive = 0x5a,
    StartFanControl = 0x5b,
    StopFanControl = 0x5c,
    NoDisplay = 0x5d,
    HasDisplay = 0x5e,
    EnableLongTermAverage = 0x6e,
    DisableLongTermAverage = 0x6f,
    FlushDataCache = 0x80,
    SetEnabledLevels = 0x82,
    SetForcedLevels = 0x83,
    EnableThermalEstimation = 0x87,
    DisableThermalEstimation = 0x88,
    ResetToDefaults = 0x84,
}

/// The answer for done.
pub const RESULT_OK: u32 = 0x01;

/// Why something failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// An address that is not word aligned or not in the controller's memory.
    Address(u32),
    /// A message for a controller that is not running.
    NotRunning,
    /// No answer in time.
    Timeout(Message),
    /// It answered, and not with done.
    Refused(Message, u32),
    /// The firmware header names a table outside its memory.
    Header(u32),
}

/// Which levels of the running state the controller may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forced {
    /// Any of them, as load asks.
    Auto,
    /// Only the lowest.
    Low,
}

/// Where the firmware keeps the tables the driver fills, from its header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tables {
    pub soft_registers: u32,
    pub state: u32,
    pub fan: u32,
    pub cac: u32,
    pub memory_registers: u32,
    pub memory_arbitration: u32,
    pub engine_pll: u32,
    pub thermal_estimation: u32,
    pub platform_power: u32,
}

/// The firmware header's address.
const HEADER: u32 = 0x1_0000;

/// The controller.
pub struct Controller<'a> {
    registers: &'a dyn Window,
    delay_us: &'a dyn Fn(u64),
}

impl core::fmt::Debug for Controller<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Controller").finish_non_exhaustive()
    }
}

/// Checks that the word at `address` is aligned and inside the memory.
fn check(address: u32) -> Result<(), Error> {
    let fits = address
        .checked_add(4)
        .is_some_and(|end| end <= firmware::SMC_RAM_END);
    if address.is_multiple_of(4) && fits {
        Ok(())
    } else {
        Err(Error::Address(address))
    }
}

impl<'a> Controller<'a> {
    /// The controller behind `registers`; `delay_us` waits.
    pub fn new(registers: &'a dyn Window, delay_us: &'a dyn Fn(u64)) -> Self {
        Self {
            registers,
            delay_us,
        }
    }

    fn indirect_read(&mut self, at: u32) -> u32 {
        self.registers.write32(reg::INDEX, at);
        self.registers.read32(reg::DATA)
    }

    fn indirect_write(&mut self, at: u32, value: u32) {
        self.registers.write32(reg::INDEX, at);
        self.registers.write32(reg::DATA, value);
    }

    fn set_auto_increment(&mut self, on: bool) {
        let v = self.registers.read32(reg::ACCESS_CNTL) & !AUTO_INCREMENT;
        let bit = if on { AUTO_INCREMENT } else { 0 };
        self.registers.write32(reg::ACCESS_CNTL, v | bit);
    }

    fn select(&mut self, address: u32) -> Result<(), Error> {
        check(address)?;
        self.registers.write32(reg::INDEX, address);
        self.set_auto_increment(false);
        Ok(())
    }

    /// The word of its memory at `address`.
    ///
    /// # Errors
    ///
    /// [`Error::Address`].
    pub fn read(&mut self, address: u32) -> Result<u32, Error> {
        self.select(address)?;
        Ok(self.registers.read32(reg::DATA))
    }

    /// Writes it.
    ///
    /// # Errors
    ///
    /// [`Error::Address`].
    pub fn write(&mut self, address: u32, value: u32) -> Result<(), Error> {
        self.select(address)?;
        self.registers.write32(reg::DATA, value);
        Ok(())
    }

    /// Copies `bytes` to its memory at `address`. The controller is
    /// big-endian: the first byte is a word's highest. A last partial word
    /// keeps the bytes past the end.
    ///
    /// # Errors
    ///
    /// [`Error::Address`], before anything is written, if any of it is
    /// outside the memory or `address` is not aligned.
    pub fn copy(&mut self, address: u32, bytes: &[u8]) -> Result<(), Error> {
        let length = u32::try_from(bytes.len()).map_err(|_| Error::Address(address))?;
        let end = address
            .checked_add(length)
            .and_then(|e| e.checked_next_multiple_of(4));
        if !address.is_multiple_of(4) || end.is_none_or(|e| e > firmware::SMC_RAM_END) {
            return Err(Error::Address(address));
        }
        let mut at = address;
        let (words, rest) = bytes.as_chunks::<4>();
        for w in words {
            self.write(at, u32::from_be_bytes(*w))?;
            at += 4;
        }
        if !rest.is_empty() {
            let mut word = self.read(at)?.to_be_bytes();
            word[..rest.len()].copy_from_slice(rest);
            self.write(at, u32::from_be_bytes(word))?;
        }
        Ok(())
    }

    /// Holds it in reset.
    pub fn reset(&mut self) {
        for _ in 0..4 {
            self.registers.read32(reg::CB_CGTT_SCLK_CTRL);
        }
        let v = self.indirect_read(indirect::RESET_CNTL);
        self.indirect_write(indirect::RESET_CNTL, v | IN_RESET);
    }

    fn clock(&mut self, on: bool) {
        let v = self.indirect_read(indirect::CLOCK_CNTL) & !CLOCK_DISABLE;
        let bit = if on { 0 } else { CLOCK_DISABLE };
        self.indirect_write(indirect::CLOCK_CNTL, v | bit);
    }

    /// Whether it is out of reset and clocked.
    pub fn is_running(&mut self) -> bool {
        // Both are read either way, as the reference reads them.
        let reset = self.indirect_read(indirect::RESET_CNTL);
        let clock = self.indirect_read(indirect::CLOCK_CNTL);
        reset & IN_RESET == 0 && clock & CLOCK_DISABLE == 0
    }

    /// Stops it and loads its firmware.
    pub fn load(&mut self, image: &firmware::Smc<'_>) {
        self.stop();
        self.registers.write32(reg::INDEX, image.start);
        self.set_auto_increment(true);
        for word in image.words() {
            self.registers.write32(reg::DATA, word);
        }
        self.set_auto_increment(false);
    }

    /// Puts the jump into the firmware at address 0 and lets it run.
    ///
    /// # Errors
    ///
    /// [`Error`] from the copy.
    pub fn start(&mut self) -> Result<(), Error> {
        self.copy(0, &JUMP_ON_START)?;
        let v = self.indirect_read(indirect::RESET_CNTL);
        self.indirect_write(indirect::RESET_CNTL, v & !IN_RESET);
        self.clock(true);
        Ok(())
    }

    /// Puts it in reset with its clock off.
    pub fn stop(&mut self) {
        self.reset();
        self.clock(false);
    }

    /// Sends `message` with no argument and waits for done.
    ///
    /// # Errors
    ///
    /// [`Error::NotRunning`], [`Error::Timeout`] or [`Error::Refused`].
    pub fn send(&mut self, message: Message) -> Result<(), Error> {
        if !self.is_running() {
            return Err(Error::NotRunning);
        }
        self.registers.write32(reg::MESSAGE, message as u32);
        for _ in 0..TIMEOUT_US {
            if self.registers.read32(reg::RESPONSE) != 0 {
                break;
            }
            (self.delay_us)(1);
        }
        // The answer is a byte (`PPSMC_Result`).
        match self.registers.read32(reg::RESPONSE) & 0xff {
            RESULT_OK => Ok(()),
            0 => Err(Error::Timeout(message)),
            other => Err(Error::Refused(message, other)),
        }
    }

    /// Sends `message` with an argument.
    ///
    /// # Errors
    ///
    /// As [`Controller::send`].
    pub fn send_with(&mut self, message: Message, argument: u32) -> Result<(), Error> {
        self.registers.write32(reg::ARGUMENT, argument);
        self.send(message)
    }

    /// Halts the firmware and waits for it to stop executing. Whether it
    /// did is the answer, and not an error: the reference goes on either way,
    /// and what a D700's controller does has not been seen.
    ///
    /// # Errors
    ///
    /// As [`Controller::send`].
    pub fn halt(&mut self) -> Result<bool, Error> {
        self.send(Message::Halt)?;
        if !self.is_running() {
            return Ok(true);
        }
        for _ in 0..TIMEOUT_US {
            if self.indirect_read(indirect::CLOCK_CNTL) & EXECUTING == 0 {
                return Ok(true);
            }
            (self.delay_us)(1);
        }
        Ok(false)
    }

    /// Makes it see what the driver changed in its memory, and run again.
    ///
    /// # Errors
    ///
    /// As [`Controller::send`].
    pub fn resume(&mut self) -> Result<(), Error> {
        self.send(Message::FlushDataCache)?;
        self.send(Message::Resume)
    }

    /// Drops any forced level and allows only the lowest, as a switch of
    /// state needs first.
    ///
    /// # Errors
    ///
    /// As [`Controller::send`].
    pub fn restrict_before_switch(&mut self) -> Result<(), Error> {
        self.send(Message::NoForcedLevel)?;
        self.send_with(Message::SetEnabledLevels, 1)
    }

    /// Forces which of a state's `levels` it uses. The order matters: no
    /// level is left forced that the new count would not enable.
    ///
    /// # Errors
    ///
    /// As [`Controller::send`].
    pub fn force(&mut self, forced: Forced, levels: u32) -> Result<(), Error> {
        self.send_with(Message::SetForcedLevels, 0)?;
        let enabled = match forced {
            Forced::Auto => levels,
            Forced::Low => 1,
        };
        self.send_with(Message::SetEnabledLevels, enabled)
    }

    /// Reads where the loaded firmware keeps its tables.
    ///
    /// # Errors
    ///
    /// [`Error::Header`] for an address outside its memory.
    pub fn tables(&mut self) -> Result<Tables, Error> {
        let mut at = |offset: u32| -> Result<u32, Error> {
            let table = self.read(HEADER + offset)?;
            check(table).map_err(|_| Error::Header(table))?;
            Ok(table)
        };
        // In the reference's order.
        let state = at(0x10)?;
        let soft_registers = at(0x0c)?;
        let memory_registers = at(0x24)?;
        let fan = at(0x14)?;
        let memory_arbitration = at(0x30)?;
        let cac = at(0x18)?;
        let thermal_estimation = at(0x40)?;
        let engine_pll = at(0x38)?;
        let platform_power = at(0x48)?;
        Ok(Tables {
            soft_registers,
            state,
            fan,
            cac,
            memory_registers,
            memory_arbitration,
            engine_pll,
            thermal_estimation,
            platform_power,
        })
    }
}
