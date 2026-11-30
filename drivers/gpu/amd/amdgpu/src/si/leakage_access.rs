// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The video BIOS's leakage table run on a live GPU before anything has
//! been checked, so it may only read the leakage register: any other access
//! it tries is refused and noted.

use core::cell::Cell;

use crate::atom;
use crate::regs::Window;

/// The leakage register's dword index.
const LEAKAGE: u32 = 0x5d;

/// Reads of the leakage register, and nothing else.
pub struct LeakageOnly<'a> {
    registers: &'a dyn Window,
    refused: Cell<Option<Refused>>,
}

/// The first access the table tried that it may not make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A read of the register at this dword index. It read as zero.
    Read(u32),
    /// A write to it, not made.
    Write(u32),
}

impl core::fmt::Debug for LeakageOnly<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LeakageOnly")
            .field("refused", &self.refused.get())
            .finish_non_exhaustive()
    }
}

impl<'a> LeakageOnly<'a> {
    #[must_use]
    pub fn new(registers: &'a dyn Window) -> Self {
        Self {
            registers,
            refused: Cell::new(None),
        }
    }

    /// What the table tried and was refused, if anything.
    #[must_use]
    pub fn refused(&self) -> Option<Refused> {
        self.refused.get()
    }

    fn refuse(&self, what: Refused) {
        if self.refused.get().is_none() {
            self.refused.set(Some(what));
        }
    }
}

impl atom::Io for LeakageOnly<'_> {
    fn read(&self, index: u32) -> u32 {
        if index == LEAKAGE {
            return self.registers.read32(super::LEAKAGE);
        }
        self.refuse(Refused::Read(index));
        0
    }

    fn write(&self, index: u32, _: u32) {
        self.refuse(Refused::Write(index));
    }

    fn delay_us(&self, _: u64) {}
}
