// SPDX-License-Identifier: MIT
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2021 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The video BIOS's `PowerPlay` table (data table 15), as Southern Islands has
//! it (table format revision 6): the power states, each a list of performance
//! levels (clocks and voltages), and the tables that say what voltage each
//! clock needs.
//!
//! The table comes out in two types. [`PowerPlay<Voltage>`] is what the BIOS
//! wrote, virtual voltage IDs and all. [`PowerPlay<Millivolts>`] is what power
//! management may use, and [`PowerPlay::resolve`] is the only way to it. So the
//! whole table is parsed before any ID is replaced, and no ID survives. Stock
//! `drm-kmod` replaced the IDs in the dependency tables before it had filled
//! them. The IDs stayed, and the D700's 650 MHz level ran at the 850 MHz
//! level's 1062 mV instead of its own 893 mV (the fork's `3aadfdfe05`).

use alloc::vec::Vec;

use super::voltage::{LeakageVoltages, Millivolts, VirtualId, Voltage};
use crate::vbios::Image;

/// The data table's index.
const POWERPLAY_INFO: usize = 15;
/// The table format revision this reads.
const FORMAT: u8 = 6;
/// The table size (`usTableSize`) from which the dependency table offsets are
/// there (the fourth form of the table's header).
const SIZE_WITH_DEPENDENCIES: usize = 66;
/// The size of a Southern Islands clock-level record.
const CLOCK_RECORD: usize = 16;
/// The most levels a state has on this hardware.
const MAX_LEVELS: usize = 5;

/// Classification: which part of `usClassification` is the user-visible kind.
pub const CLASS_UI_MASK: u16 = 0x0007;
/// The kinds: on battery, and for performance.
pub const CLASS_UI_BATTERY: u16 = 1;
pub const CLASS_UI_PERFORMANCE: u16 = 5;
/// The state the GPU boots in.
pub const CLASS_BOOT: u16 = 0x0008;
/// A thermal state.
pub const CLASS_THERMAL: u16 = 0x0010;

/// A clock in units of 10 kHz, as the tables write it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Clock10Khz(pub u32);

/// One performance level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level<V> {
    pub engine: Clock10Khz,
    pub memory: Clock10Khz,
    pub vddc: V,
    /// The memory interface's voltage, always written in millivolts.
    pub vddci: Millivolts,
    /// The PCI Express generation the level asks for, as the table encodes it.
    pub pcie_gen: u8,
}

/// A power state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State<V> {
    pub class: u16,
    pub class2: u16,
    pub levels: Vec<Level<V>>,
}

/// A row of a clock-to-voltage table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dependency<V> {
    pub clock: Clock10Khz,
    pub voltage: V,
}

/// The table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowerPlay<V> {
    /// The platform capability bits.
    pub platform_caps: u32,
    pub states: Vec<State<V>>,
    /// The core voltage each engine clock needs.
    pub vddc_on_engine: Vec<Dependency<V>>,
    /// The core voltage each memory clock needs.
    pub vddc_on_memory: Vec<Dependency<V>>,
    /// The memory interface voltage each memory clock needs.
    pub vddci_on_memory: Vec<Dependency<V>>,
}

/// Why a table was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No `PowerPlay` table, or not format revision 6.
    Revision,
    /// A part of the table lies past the image or makes no sense.
    Malformed,
    /// A voltage in `0xff00..=0xffff` that is no ID this generation has.
    BadVoltage(u16),
    /// A virtual voltage ID the video BIOS gave no voltage. Nothing is
    /// guessed for it: the GPU keeps its boot clocks.
    Unresolved(VirtualId),
}

/// Bounds-checked reads relative to the table's start.
#[derive(Clone, Copy)]
struct Table<'a>(&'a [u8]);

impl Table<'_> {
    fn u8(self, at: usize) -> Result<u8, Error> {
        self.0.get(at).copied().ok_or(Error::Malformed)
    }

    fn u16(self, at: usize) -> Result<u16, Error> {
        Ok(u16::from_le_bytes([self.u8(at)?, self.u8(at + 1)?]))
    }

    fn u32(self, at: usize) -> Result<u32, Error> {
        Ok(u32::from(self.u16(at)?) | (u32::from(self.u16(at + 2)?) << 16))
    }

    /// A 24-bit clock: 16 low bits, then 8 high.
    fn clock(self, at: usize) -> Result<Clock10Khz, Error> {
        Ok(Clock10Khz(
            u32::from(self.u16(at)?) | (u32::from(self.u8(at + 2)?) << 16),
        ))
    }

    fn voltage(self, at: usize) -> Result<Voltage, Error> {
        let raw = self.u16(at)?;
        Voltage::from_raw(raw).ok_or(Error::BadVoltage(raw))
    }

    /// The clock-to-voltage table whose offset is at `pointer`; empty for
    /// offset 0.
    fn dependencies(self, pointer: usize) -> Result<Vec<Dependency<Voltage>>, Error> {
        let at = usize::from(self.u16(pointer)?);
        if at == 0 {
            return Ok(Vec::new());
        }
        (0..usize::from(self.u8(at)?))
            .map(|i| {
                // Records of a 24-bit clock and a voltage, after the count.
                let record = at + 1 + 5 * i;
                Ok(Dependency {
                    clock: self.clock(record)?,
                    voltage: self.voltage(record + 3)?,
                })
            })
            .collect()
    }
}

impl PowerPlay<Voltage> {
    /// Reads the image's `PowerPlay` table.
    ///
    /// # Errors
    ///
    /// [`Error`] if it is absent, of another revision, or malformed.
    pub fn parse(image: &Image) -> Result<Self, Error> {
        let start = image.data_table(POWERPLAY_INFO).ok_or(Error::Revision)?;
        // The data table header: size, format and content revisions. The
        // header's size bounds every read.
        let rest = image.bytes.get(start..).ok_or(Error::Malformed)?;
        let size = usize::from(Table(rest).u16(0)?);
        let t = Table(rest.get(..size).ok_or(Error::Malformed)?);
        if t.u8(2)? != FORMAT {
            return Err(Error::Revision);
        }
        let table_size = usize::from(t.u16(19)?);
        let (vddc_on_engine, vddci_on_memory, vddc_on_memory) =
            if table_size >= SIZE_WITH_DEPENDENCIES {
                (
                    t.dependencies(54)?,
                    t.dependencies(56)?,
                    t.dependencies(58)?,
                )
            } else {
                (Vec::new(), Vec::new(), Vec::new())
            };
        Ok(Self {
            platform_caps: t.u32(21)?,
            states: states(t)?,
            vddc_on_engine,
            vddc_on_memory,
            vddci_on_memory,
        })
    }

    /// Replaces every virtual voltage ID with this GPU's voltage, then makes
    /// each dependency table rise: no row asks for more than the row above it,
    /// as the reference does after replacing.
    ///
    /// # Errors
    ///
    /// [`Error::Unresolved`] for an ID with no voltage.
    pub fn resolve(&self, bins: &LeakageVoltages) -> Result<PowerPlay<Millivolts>, Error> {
        let one = |v: Voltage| match v {
            Voltage::Fixed(mv) => Ok(mv),
            Voltage::Virtual(id) => bins.resolve(v).ok_or(Error::Unresolved(id)),
        };
        let table = |rows: &[Dependency<Voltage>]| -> Result<Vec<_>, Error> {
            let mut out = rows
                .iter()
                .map(|d| {
                    Ok(Dependency {
                        clock: d.clock,
                        voltage: one(d.voltage)?,
                    })
                })
                .collect::<Result<Vec<_>, Error>>()?;
            for i in (1..out.len()).rev() {
                out[i - 1].voltage = out[i - 1].voltage.min(out[i].voltage);
            }
            Ok(out)
        };
        let states = self
            .states
            .iter()
            .map(|s| {
                let levels = s
                    .levels
                    .iter()
                    .map(|l| {
                        Ok(Level {
                            engine: l.engine,
                            memory: l.memory,
                            vddc: one(l.vddc)?,
                            vddci: l.vddci,
                            pcie_gen: l.pcie_gen,
                        })
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                Ok(State {
                    class: s.class,
                    class2: s.class2,
                    levels,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(PowerPlay {
            platform_caps: self.platform_caps,
            states,
            vddc_on_engine: table(&self.vddc_on_engine)?,
            vddc_on_memory: table(&self.vddc_on_memory)?,
            vddci_on_memory: table(&self.vddci_on_memory)?,
        })
    }
}

/// The power states: the state array's entries, each naming a non-clock record
/// and a list of clock records.
fn states(t: Table<'_>) -> Result<Vec<State<Voltage>>, Error> {
    let state_array = usize::from(t.u16(9)?);
    let clock_array = usize::from(t.u16(11)?);
    let non_clock_array = usize::from(t.u16(13)?);
    let clock_count = usize::from(t.u8(clock_array)?);
    let clock_size = usize::from(t.u8(clock_array + 1)?);
    let non_clock_count = usize::from(t.u8(non_clock_array)?);
    let non_clock_size = usize::from(t.u8(non_clock_array + 1)?);
    // A non-clock record is read as far as its second classification.
    if clock_size < CLOCK_RECORD || non_clock_size < 11 {
        return Err(Error::Malformed);
    }
    let mut at = state_array + 1;
    let mut out = Vec::new();
    for _ in 0..t.u8(state_array)? {
        // A state: its level count, its non-clock index, its clock indices.
        let count = usize::from(t.u8(at)?);
        let non_clock = usize::from(t.u8(at + 1)?);
        if non_clock >= non_clock_count {
            return Err(Error::Malformed);
        }
        let record = non_clock_array + 2 + non_clock * non_clock_size;
        let mut levels = Vec::new();
        for i in 0..count {
            let index = usize::from(t.u8(at + 2 + i)?);
            // As the reference: an index past the array is passed over, and no
            // more levels are kept than the hardware has.
            if index >= clock_count || levels.len() == MAX_LEVELS {
                continue;
            }
            let c = clock_array + 2 + index * clock_size;
            levels.push(Level {
                engine: t.clock(c)?,
                memory: t.clock(c + 3)?,
                vddc: t.voltage(c + 6)?,
                vddci: Millivolts(t.u16(c + 8)?),
                pcie_gen: t.u8(c + 10)?,
            });
        }
        out.push(State {
            class: t.u16(record)?,
            class2: t.u16(record + 9)?,
            levels,
        });
        at += 2 + count;
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A clock level: (engine, memory, vddc, vddci).
    type Record = (u32, u32, u16, u16);

    fn put16(b: &mut [u8], at: usize, v: u16) {
        b[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn push_clock(b: &mut Vec<u8>, clock: u32) {
        b.extend_from_slice(&clock.to_le_bytes()[..3]);
    }

    /// An image whose only table is a `PowerPlay` table with one state of the
    /// given levels and an engine-clock dependency table.
    fn image(levels: &[Record], on_engine: &[(u32, u16)]) -> Image {
        let mut t = alloc::vec![0u8; SIZE_WITH_DEPENDENCIES];
        t[2] = FORMAT;
        put16(&mut t, 19, 66);
        let len = |t: &Vec<u8>| u16::try_from(t.len()).unwrap();
        let count = |n: usize| u8::try_from(n).unwrap();
        // The state array: one state naming every clock record in turn.
        let at = len(&t);
        put16(&mut t, 9, at);
        t.extend_from_slice(&[1, count(levels.len()), 0]);
        t.extend((0..levels.len()).map(count));
        let at = len(&t);
        put16(&mut t, 11, at);
        t.extend_from_slice(&[count(levels.len()), 16]);
        for (engine, memory, vddc, vddci) in levels {
            push_clock(&mut t, *engine);
            push_clock(&mut t, *memory);
            t.extend_from_slice(&vddc.to_le_bytes());
            t.extend_from_slice(&vddci.to_le_bytes());
            t.extend_from_slice(&[2, 0, 0, 0, 0, 0]);
        }
        let at = len(&t);
        put16(&mut t, 13, at);
        t.extend_from_slice(&[1, 12]);
        let mut non_clock = [0u8; 12];
        put16(&mut non_clock, 0, CLASS_UI_PERFORMANCE);
        t.extend_from_slice(&non_clock);
        let at = len(&t);
        put16(&mut t, 54, at);
        t.push(count(on_engine.len()));
        for (clock, voltage) in on_engine {
            push_clock(&mut t, *clock);
            t.extend_from_slice(&voltage.to_le_bytes());
        }
        let size = len(&t);
        put16(&mut t, 0, size);

        // The image around it: the ROM signature, the ATOM header, an empty
        // command list and a data list whose entry 15 is the table.
        let mut b = alloc::vec![0u8; 0x200];
        b[0] = 0x55;
        b[1] = 0xaa;
        put16(&mut b, 0x48, 0x60);
        b[0x64..0x68].copy_from_slice(b"ATOM");
        put16(&mut b, 0x60 + 0x1e, 0x100);
        put16(&mut b, 0x60 + 0x20, 0x140);
        put16(&mut b, 0x100, 4);
        put16(&mut b, 0x140, 4 + 2 * 16);
        put16(&mut b, 0x144 + 2 * POWERPLAY_INFO, 0x200);
        b.extend_from_slice(&t);
        Image::parse(b).unwrap()
    }

    /// The D700's performance levels and the voltages its dependency table
    /// gives their clocks.
    fn d700() -> Image {
        image(
            &[
                (30_000, 15_000, 825, 1000),
                (45_000, 137_000, 881, 1000),
                (65_000, 137_000, 0xff01, 1000),
                (85_000, 137_000, 0xff02, 1000),
            ],
            &[
                (30_000, 825),
                (45_000, 881),
                (65_000, 0xff01),
                (85_000, 0xff02),
            ],
        )
    }

    #[test]
    fn the_table_is_read_with_its_virtual_ids_kept() {
        let p = PowerPlay::parse(&d700()).unwrap();
        assert_eq!(p.states.len(), 1);
        assert_eq!(p.states[0].class & CLASS_UI_MASK, CLASS_UI_PERFORMANCE);
        let l = p.states[0].levels[2];
        assert_eq!(
            (l.engine, l.memory),
            (Clock10Khz(65_000), Clock10Khz(137_000))
        );
        assert_eq!(Some(l.vddc), Voltage::from_raw(0xff01));
        assert_eq!(Some(p.vddc_on_engine[3].voltage), Voltage::from_raw(0xff02));
        assert!(p.vddc_on_memory.is_empty());
    }

    #[test]
    fn resolving_replaces_the_ids_in_the_levels_and_the_dependency_tables() {
        let bins = LeakageVoltages::from_array([Some(893), Some(1062), None, None]);
        let p = PowerPlay::parse(&d700()).unwrap().resolve(&bins).unwrap();
        let levels: Vec<u16> = p.states[0].levels.iter().map(|l| l.vddc.0).collect();
        let table: Vec<u16> = p.vddc_on_engine.iter().map(|d| d.voltage.0).collect();
        assert_eq!(levels, [825, 881, 893, 1062]);
        assert_eq!(table, [825, 881, 893, 1062]);
    }

    #[test]
    fn an_id_without_a_voltage_refuses_the_whole_table() {
        let bins = LeakageVoltages::from_array([Some(893), None, None, None]);
        let id = match Voltage::from_raw(0xff02) {
            Some(Voltage::Virtual(id)) => id,
            _ => unreachable!(),
        };
        assert_eq!(
            PowerPlay::parse(&d700()).unwrap().resolve(&bins),
            Err(Error::Unresolved(id))
        );
    }

    #[test]
    fn a_dependency_row_asks_for_no_more_than_the_row_above() {
        let i = image(&[], &[(30_000, 950), (45_000, 881), (65_000, 893)]);
        let p = PowerPlay::parse(&i)
            .unwrap()
            .resolve(&LeakageVoltages::default())
            .unwrap();
        let table: Vec<u16> = p.vddc_on_engine.iter().map(|d| d.voltage.0).collect();
        assert_eq!(table, [881, 881, 893]);
    }

    #[test]
    fn a_table_cut_short_or_of_another_revision_is_refused() {
        let whole = d700();
        let start = whole.data_table(POWERPLAY_INFO).unwrap();
        // Say the table ends before its arrays.
        let mut cut = whole.clone();
        put16(&mut cut.bytes, start, 70);
        assert_eq!(PowerPlay::parse(&cut), Err(Error::Malformed));
        let mut other = whole;
        other.bytes[start + 2] = 7;
        assert_eq!(PowerPlay::parse(&other), Err(Error::Revision));
    }
}
