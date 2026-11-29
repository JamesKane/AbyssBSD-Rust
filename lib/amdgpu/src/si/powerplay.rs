// SPDX-License-Identifier: MIT
// Copyright 2013 Advanced Micro Devices, Inc.
// Copyright 2021 Advanced Micro Devices, Inc.
// Copyright (c) 2026 The AbyssBSD Project
//! The video BIOS's `PowerPlay` table (data table 15), as Southern Islands has
//! it (table format revision 6): the power states, each a list of performance
//! levels (clocks and voltages), and the tables that say what voltage each
//! clock needs.
//!
//! It also holds the power limits, the leakage voltages power containment
//! works from, the regulator's phase-shedding limits and a fan table.
//!
//! The table comes out in two types. [`PowerPlay<Voltage>`] is what the BIOS
//! wrote, virtual voltage IDs and all. [`PowerPlay<Millivolts>`] is what power
//! management may use, and [`PowerPlay::resolve`] is the only way to it. So the
//! whole table is parsed before any ID is replaced, and no ID survives. Stock
//! `drm-kmod` replaced the IDs in the dependency tables before it had filled
//! them. The IDs stayed, and the D700's 650 MHz level ran at the 850 MHz
//! level's 1062 mV instead of its own 893 mV (the fork's `3aadfdfe05`).
//! Resolving also gives the boot state the boot clocks and voltages of
//! `FirmwareInfo`, as the reference does in place of what the state says.
//!
//! The extended header's tables are not read: on the D700 it names only the
//! video encoder's (stage S5).

use alloc::vec::Vec;

use super::firmware_info::BootDefaults;
use super::voltage::{LeakageVoltages, Millivolts, VirtualId, Voltage};
use crate::vbios::Image;

/// The data table's index.
const POWERPLAY_INFO: usize = 15;
/// The table format revision this reads.
const FORMAT: u8 = 6;
/// The table size from which the fan table's offset is there (the third
/// form).
const SIZE_WITH_FAN: usize = 46;
/// The table size (`usTableSize`) from which the dependency table offsets are
/// there (the fourth form of the table's header).
const SIZE_WITH_DEPENDENCIES: usize = 66;
/// The size from which the power limits are there (the fifth form).
const SIZE_WITH_LIMITS: usize = 88;
/// The platform capability bit that says the leakage voltage rows have the
/// other layout (and that voltages are found another way).
const CAP_EVV: u32 = 0x0080_0000;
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
/// The state for the machine's low-power ACPI states.
pub const CLASS_ACPI: u16 = 0x1000;
/// A state's capability bit: only with a single display.
pub const SINGLE_DISPLAY_ONLY: u32 = 0x0000_0001;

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
    /// The state's capability bits.
    pub caps: u32,
    pub levels: Vec<Level<V>>,
}

/// A row of a clock-to-voltage table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dependency<V> {
    pub clock: Clock10Khz,
    pub voltage: V,
}

/// The power limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The power the board may draw, in watts.
    pub tdp: u32,
    /// The power at which containment starts to hold clocks back, in watts.
    pub near_tdp: u32,
    /// How far above `tdp` the user may raise the limit, in percent.
    pub tdp_overdrive_percent: u16,
    pub sq_ramping_threshold: u32,
    /// The die's leakage current, as the containment tables use it.
    pub cac_leakage: u32,
    /// In milliohms times 100.
    pub load_line_slope: u16,
}

/// A row of the leakage table: the standard voltage of the core-voltage
/// dependency table's row at the same index, and its leakage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacLeakage<V> {
    pub voltage: V,
    pub leakage: u32,
}

/// Below these clocks and this voltage, regulator phases may be shed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhaseLimit<V> {
    pub voltage: V,
    pub engine: Clock10Khz,
    pub memory: Clock10Khz,
}

/// The fan table. Temperatures are in hundredths of a degree Celsius, duty
/// cycles in hundredths of a percent. The Mac Pro's one fan is the system
/// management controller's, not the GPU's; power management reads the table
/// all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fan {
    pub format: u8,
    pub hysteresis: u8,
    pub temperature_min: u16,
    pub temperature_mid: u16,
    pub temperature_high: u16,
    pub duty_min: u16,
    pub duty_mid: u16,
    pub duty_high: u16,
    pub temperature_max: u16,
}

/// The table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowerPlay<V> {
    /// The platform capability bits.
    pub platform_caps: u32,
    /// Microseconds a change of back bias takes; but on a board whose
    /// regulator-hot signal's pin is configurable (the D700's capability
    /// word says so) it is that pin's number: the Mac Pro's 6, which the
    /// reference writes to the controller as the pin.
    pub backbias_time_or_hot_pin: u16,
    /// Microseconds a change of voltage takes.
    pub voltage_time_us: u16,
    /// The thermal controller's type; 0 is none.
    pub thermal_controller: u8,
    /// Its fan's tachometer pulses per turn; 0 if not said.
    pub fan_pulses_per_turn: u8,
    /// No fan is connected to the thermal controller.
    pub no_fan: bool,
    pub limits: Option<Limits>,
    pub cac_leakage: Vec<CacLeakage<V>>,
    pub phase_limits: Vec<PhaseLimit<V>>,
    pub fan: Option<Fan>,
    /// The highest core voltage any level of any state asks for, the boot
    /// state's as the table wrote it. Known once resolved.
    pub max_level_vddc: Option<Millivolts>,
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
    /// Something no board here has, so nothing reads it: leakage voltages
    /// found at run time (`EVV`), or clock limits for battery power.
    Unsupported,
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

    /// The count and the offset of the first record of the table whose
    /// offset is at `pointer`; no records for offset 0.
    fn records(self, pointer: usize) -> Result<(usize, usize), Error> {
        match usize::from(self.u16(pointer)?) {
            0 => Ok((0, 0)),
            at => Ok((usize::from(self.u8(at)?), at + 1)),
        }
    }

    fn limits(self) -> Result<Limits, Error> {
        Ok(Limits {
            tdp: self.u32(66)?,
            near_tdp: self.u32(70)?,
            sq_ramping_threshold: self.u32(74)?,
            cac_leakage: self.u32(80)?,
            tdp_overdrive_percent: self.u16(84)?,
            load_line_slope: self.u16(86)?,
        })
    }

    /// The leakage table: 6-byte records of a voltage and its leakage.
    fn cac_leakage(self, pointer: usize) -> Result<Vec<CacLeakage<Voltage>>, Error> {
        let (count, first) = self.records(pointer)?;
        (0..count)
            .map(|i| {
                Ok(CacLeakage {
                    voltage: self.voltage(first + 6 * i)?,
                    leakage: self.u32(first + 6 * i + 2)?,
                })
            })
            .collect()
    }

    /// The phase-shedding limits: 8-byte records of a voltage and two
    /// 24-bit clocks.
    fn phase_limits(self, pointer: usize) -> Result<Vec<PhaseLimit<Voltage>>, Error> {
        let (count, first) = self.records(pointer)?;
        (0..count)
            .map(|i| {
                let record = first + 8 * i;
                Ok(PhaseLimit {
                    voltage: self.voltage(record)?,
                    engine: self.clock(record + 2)?,
                    memory: self.clock(record + 5)?,
                })
            })
            .collect()
    }

    fn fan(self, pointer: usize) -> Result<Option<Fan>, Error> {
        let at = usize::from(self.u16(pointer)?);
        if at == 0 {
            return Ok(None);
        }
        let format = self.u8(at)?;
        Ok(Some(Fan {
            format,
            hysteresis: self.u8(at + 1)?,
            temperature_min: self.u16(at + 2)?,
            temperature_mid: self.u16(at + 4)?,
            temperature_high: self.u16(at + 6)?,
            duty_min: self.u16(at + 8)?,
            duty_mid: self.u16(at + 10)?,
            duty_high: self.u16(at + 12)?,
            // The first form has no maximum: 109 degrees.
            temperature_max: if format >= 2 {
                self.u16(at + 14)?
            } else {
                10_900
            },
        }))
    }

    /// The clock-to-voltage table whose offset is at `pointer`; empty for
    /// offset 0.
    fn dependencies(self, pointer: usize) -> Result<Vec<Dependency<Voltage>>, Error> {
        let (count, first) = self.records(pointer)?;
        (0..count)
            .map(|i| {
                // Records of a 24-bit clock and a voltage.
                let record = first + 5 * i;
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
        let platform_caps = t.u32(21)?;
        if platform_caps & CAP_EVV != 0 {
            return Err(Error::Unsupported);
        }
        let mut out = Self {
            platform_caps,
            backbias_time_or_hot_pin: t.u16(15)?,
            voltage_time_us: t.u16(17)?,
            thermal_controller: t.u8(25)?,
            // The fan parameters' low four bits, three bytes further.
            fan_pulses_per_turn: t.u8(28)? & 0x0f,
            no_fan: t.u8(28)? & 0x80 != 0,
            limits: None,
            cac_leakage: Vec::new(),
            phase_limits: Vec::new(),
            fan: None,
            max_level_vddc: None,
            states: states(t)?,
            vddc_on_engine: Vec::new(),
            vddc_on_memory: Vec::new(),
            vddci_on_memory: Vec::new(),
        };
        // Each longer form of the header adds fields.
        if table_size >= SIZE_WITH_FAN {
            out.fan = t.fan(42)?;
        }
        if table_size >= SIZE_WITH_DEPENDENCIES {
            if t.u16(60)? != 0 {
                return Err(Error::Unsupported);
            }
            out.vddc_on_engine = t.dependencies(54)?;
            out.vddci_on_memory = t.dependencies(56)?;
            out.vddc_on_memory = t.dependencies(58)?;
            out.phase_limits = t.phase_limits(62)?;
        }
        if table_size >= SIZE_WITH_LIMITS {
            out.limits = Some(t.limits()?);
            out.cac_leakage = t.cac_leakage(78)?;
        }
        Ok(out)
    }

    /// Replaces every virtual voltage ID with this GPU's voltage, then makes
    /// each dependency table rise: no row asks for more than the row above it,
    /// as the reference does after replacing. The boot state's levels get the
    /// boot clocks and voltages of `FirmwareInfo`.
    ///
    /// # Errors
    ///
    /// [`Error::Unresolved`] for an ID with no voltage.
    pub fn resolve(
        &self,
        bins: &LeakageVoltages,
        boot: &BootDefaults,
    ) -> Result<PowerPlay<Millivolts>, Error> {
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
        let mut highest = None;
        let states = self
            .states
            .iter()
            .map(|s| {
                let levels = s
                    .levels
                    .iter()
                    .map(|l| {
                        // The ID is looked up even in the boot state, which
                        // then takes the boot values.
                        let mut level = Level {
                            engine: l.engine,
                            memory: l.memory,
                            vddc: one(l.vddc)?,
                            vddci: l.vddci,
                            pcie_gen: l.pcie_gen,
                        };
                        highest = highest.max(Some(level.vddc));
                        if s.class & CLASS_BOOT != 0 {
                            level.engine = Clock10Khz(boot.engine);
                            level.memory = Clock10Khz(boot.memory);
                            level.vddc = boot.vddc;
                            level.vddci = boot.vddci;
                        }
                        Ok(level)
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                Ok(State {
                    class: s.class,
                    class2: s.class2,
                    caps: s.caps,
                    levels,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let cac_leakage = self
            .cac_leakage
            .iter()
            .map(|c| {
                Ok(CacLeakage {
                    voltage: one(c.voltage)?,
                    leakage: c.leakage,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let phase_limits = self
            .phase_limits
            .iter()
            .map(|p| {
                Ok(PhaseLimit {
                    voltage: one(p.voltage)?,
                    engine: p.engine,
                    memory: p.memory,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(PowerPlay {
            platform_caps: self.platform_caps,
            backbias_time_or_hot_pin: self.backbias_time_or_hot_pin,
            voltage_time_us: self.voltage_time_us,
            thermal_controller: self.thermal_controller,
            fan_pulses_per_turn: self.fan_pulses_per_turn,
            no_fan: self.no_fan,
            limits: self.limits,
            cac_leakage,
            phase_limits,
            fan: self.fan,
            max_level_vddc: highest,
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
            // After the classification and two temperatures.
            caps: t.u32(record + 4)?,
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

    fn boot() -> BootDefaults {
        BootDefaults {
            engine: 45_000,
            memory: 15_000,
            vddc: Millivolts(950),
            vddci: Millivolts(900),
            mvdd: Millivolts(1500),
        }
    }

    #[test]
    fn the_boot_state_takes_the_boot_clocks_and_voltages() {
        let mut i = image(&[(85_000, 137_000, 0xff01, 800)], &[]);
        // Say the one state is the boot state.
        let at = i.data_table(POWERPLAY_INFO).unwrap();
        let non_clock = at + usize::from(Table(&i.bytes[at..]).u16(13).unwrap());
        put16(&mut i.bytes, non_clock + 2, CLASS_BOOT);
        let bins = LeakageVoltages::from_array([Some(893), None, None, None]);
        let p = PowerPlay::parse(&i)
            .unwrap()
            .resolve(&bins, &boot())
            .unwrap();
        let l = p.states[0].levels[0];
        assert_eq!(
            (l.engine.0, l.memory.0, l.vddc.0, l.vddci.0),
            (45_000, 15_000, 950, 900)
        );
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
        let p = PowerPlay::parse(&d700())
            .unwrap()
            .resolve(&bins, &boot())
            .unwrap();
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
            PowerPlay::parse(&d700()).unwrap().resolve(&bins, &boot()),
            Err(Error::Unresolved(id))
        );
    }

    #[test]
    fn a_dependency_row_asks_for_no_more_than_the_row_above() {
        let i = image(&[], &[(30_000, 950), (45_000, 881), (65_000, 893)]);
        let p = PowerPlay::parse(&i)
            .unwrap()
            .resolve(&LeakageVoltages::default(), &boot())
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
