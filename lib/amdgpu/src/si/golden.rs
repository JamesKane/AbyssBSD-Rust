// SPDX-License-Identifier: MIT
// Copyright 2008 Advanced Micro Devices, Inc.
// Copyright 2008 Red Hat Inc.
// Copyright 2009 Jerome Glisse.
// Copyright 2015 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The "golden" register settings: the fixed values AMD sets in a GPU before
//! anything else is started (`si_init_golden_registers`, which the common
//! block's hardware initialisation runs first). They come before power
//! management: [`apply`] is to be called before
//! [`super::dpm::set_up`].
//!
//! The tables are [`super::golden_tables`]; nothing in the machine's trace
//! covers them, since the logging patch traced power management only.

use alloc::string::String;
use alloc::vec::Vec;

use super::golden_tables::{CLOCK_GATING, GENERAL, GENERAL_2, RUN_LIST};
use crate::regs::Window;

/// One setting: a register, the bits cleared and the bits then set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The register's dword index.
    pub register: u32,
    pub clear: u32,
    pub set: u32,
}

/// The data register of the PCI Express index pair (`AMDGPU_PCIE_DATA`): what
/// it reads is whatever the index register (`0xc`) points at. Two entries of
/// the tables set an index and then change part of what is there.
const PCIE_DATA: u32 = 0xd;

/// An entry that clears every bit writes the whole register.
const WHOLE: u32 = u32::MAX;

impl Entry {
    pub(super) const fn new(register: u32, clear: u32, set: u32) -> Self {
        Self {
            register,
            clear,
            set,
        }
    }

    /// What the register holding `now` is to hold. As the reference does for
    /// chips of this age, the bits set are not limited to those cleared: a
    /// few entries set more.
    fn value(self, now: u32) -> u32 {
        (now & !self.clear) | self.set
    }

    fn offset(self) -> usize {
        self.register as usize * 4
    }
}

/// Tahiti's settings, in the order the reference writes them.
pub fn tahiti() -> impl Iterator<Item = Entry> {
    GENERAL
        .into_iter()
        .chain(RUN_LIST)
        .chain(CLOCK_GATING)
        .chain(GENERAL_2)
}

/// Writes `entries`, in order, which the index pairs and the unit selection
/// among them depend on. A register written whole is not read first.
pub fn apply(registers: &dyn Window, entries: impl Iterator<Item = Entry>) {
    for entry in entries {
        let now = if entry.clear == WHOLE {
            0
        } else {
            registers.read32(entry.offset())
        };
        registers.write32(entry.offset(), entry.value(now));
    }
}

/// A setting a GPU does not hold yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Difference {
    pub register: u32,
    pub now: u32,
    pub would_be: u32,
}

/// What [`apply`] would change, writing nothing, for the log: only of the
/// entries that change part of a register. The reference reads those
/// registers, early, with the GPU as the firmware left it but for the
/// entries before them; it never reads the others, and nothing shows that
/// reading them is safe. The entries on [`PCIE_DATA`] are left out too:
/// without the index written first, a read says nothing about them. Also how
/// many entries were previewed.
#[must_use]
pub fn preview(
    registers: &dyn Window,
    entries: impl Iterator<Item = Entry>,
) -> (Vec<Difference>, usize) {
    let mut checked = 0;
    let differences = entries
        .filter(|e| previewed(*e))
        .filter_map(|entry| {
            checked += 1;
            let now = registers.read32(entry.offset());
            let would_be = entry.value(now);
            (would_be != now).then_some(Difference {
                register: entry.register,
                now,
                would_be,
            })
        })
        .collect();
    (differences, checked)
}

/// What a line of the preview starts with, before the GPU's PCI bus number.
const PREFIX: &str = "si golden ";

/// A difference on the GPU on PCI bus `bus` as a log line, in hexadecimal
/// but for the bus: `si golden <bus>: <register> <now> <would be>`.
#[must_use]
pub fn line(bus: u8, d: &Difference) -> String {
    alloc::format!(
        "{PREFIX}{bus}: {:x} {:08x} {:08x}",
        d.register,
        d.now,
        d.would_be
    )
}

/// A log line of [`line`]'s, if `text` holds one.
#[must_use]
pub fn parse_line(text: &str) -> Option<(u8, Difference)> {
    let rest = &text[text.find(PREFIX)? + PREFIX.len()..];
    let (bus, rest) = rest.split_once(':')?;
    let mut words = rest.split_whitespace();
    let mut hex = || u32::from_str_radix(words.next()?, 16).ok();
    let difference = Difference {
        register: hex()?,
        now: hex()?,
        would_be: hex()?,
    };
    Some((bus.parse().ok()?, difference))
}

fn previewed(entry: Entry) -> bool {
    entry.clear != WHOLE && entry.register != PCIE_DATA
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use std::collections::BTreeMap;

    use super::*;

    /// Chooses which units the writes after it reach.
    const UNIT_SELECT: u32 = 0x200b;
    /// Every shader engine, shader array and instance.
    const EVERY_UNIT: u32 = 0xe000_0000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Access {
        Read(u32),
        Write(u32, u32),
    }

    /// Registers that all start as `fill`, and what was done to them.
    struct Registers {
        fill: u32,
        values: RefCell<BTreeMap<u32, u32>>,
        done: RefCell<Vec<Access>>,
    }

    impl Registers {
        fn new(fill: u32) -> Self {
            Self {
                fill,
                values: RefCell::default(),
                done: RefCell::default(),
            }
        }
        fn value(&self, register: u32) -> u32 {
            *self.values.borrow().get(&register).unwrap_or(&self.fill)
        }
    }

    impl Window for Registers {
        fn read32(&self, offset: usize) -> u32 {
            let register = u32::try_from(offset / 4).unwrap();
            self.done.borrow_mut().push(Access::Read(register));
            self.value(register)
        }
        fn write32(&self, offset: usize, value: u32) {
            let register = u32::try_from(offset / 4).unwrap();
            self.done.borrow_mut().push(Access::Write(register, value));
            self.values.borrow_mut().insert(register, value);
        }
    }

    #[test]
    fn a_whole_register_is_written_unread_and_a_part_keeps_the_rest() {
        let registers = Registers::new(0xaaaa_aaaa);
        let entries = [
            Entry::new(1, WHOLE, 0x1234),
            Entry::new(2, 0x0000_ff00, 0x0000_1100),
            // Bits set beyond the bits cleared are set all the same.
            Entry::new(3, 0x0000_0200, 0x0000_02fb),
        ];
        apply(&registers, entries.into_iter());
        assert_eq!(
            *registers.done.borrow(),
            [
                Access::Write(1, 0x1234),
                Access::Read(2),
                Access::Write(2, 0xaaaa_11aa),
                Access::Read(3),
                Access::Write(3, 0xaaaa_aafb),
            ]
        );
    }

    #[test]
    fn tahitis_tables_are_written_whole_and_in_order() {
        assert_eq!(
            [
                GENERAL.len(),
                RUN_LIST.len(),
                CLOCK_GATING.len(),
                GENERAL_2.len()
            ],
            [36, 7, 126, 1]
        );
        // Two of the general table's entries set bits they do not clear.
        for at in [25, 32] {
            assert_ne!(GENERAL[at].set & !GENERAL[at].clear, 0, "entry {at}");
        }
        let registers = Registers::new(0);
        apply(&registers, tahiti());
        let written: Vec<u32> = registers
            .done
            .borrow()
            .iter()
            .filter_map(|a| match a {
                Access::Write(r, _) => Some(*r),
                Access::Read(_) => None,
            })
            .collect();
        assert!(written.iter().copied().eq(tahiti().map(|e| e.register)));
        // The unit selection is left reaching every unit.
        assert_eq!(registers.value(UNIT_SELECT), EVERY_UNIT);
    }

    #[test]
    fn a_preview_line_reads_back() {
        let d = Difference {
            register: 0x17bc,
            now: 1,
            would_be: 0x11,
        };
        let logged = alloc::format!("host kernel: drmn1: {}", line(6, &d));
        assert_eq!(parse_line(&logged), Some((6, d)));
        assert_eq!(parse_line("golden settings: 3 of 41 previewed"), None);
        assert_eq!(parse_line("si golden 6: 17bc 1"), None);
    }

    #[test]
    fn each_change_to_the_pcie_data_follows_its_index() {
        const PCIE_INDEX: u32 = 0xc;
        let entries: Vec<Entry> = tahiti().collect();
        let data: Vec<usize> = (0..entries.len())
            .filter(|i| entries[*i].register == PCIE_DATA)
            .collect();
        assert_eq!(data.len(), 2);
        for at in data {
            let index = entries[at - 1];
            assert_eq!((index.register, index.clear), (PCIE_INDEX, WHOLE));
        }
    }

    #[test]
    fn the_preview_reads_only_the_partial_entries_and_writes_nothing() {
        let registers = Registers::new(0);
        let (differences, checked) = preview(&registers, tahiti());
        let partial: Vec<Access> = tahiti()
            .filter(|e| e.clear != WHOLE && e.register != PCIE_DATA)
            .map(|e| Access::Read(e.register))
            .collect();
        assert_eq!(*registers.done.borrow(), partial);
        assert_eq!((checked, partial.len()), (41, 41));
        assert!(!partial.contains(&Access::Read(PCIE_DATA)));
        assert!(!differences.is_empty() && differences.len() <= checked);
        // Once applied, nothing is left to change.
        apply(&registers, tahiti());
        assert_eq!(preview(&registers, tahiti()).0, []);
    }
}
