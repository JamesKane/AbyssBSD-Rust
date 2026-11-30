// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The Mac Pro's own two video BIOSes. They are AMD's and Apple's, so they are
//! not in the repository: these tests run when `AMDGPU_SI_VBIOS_DIR` names a
//! directory holding `vbios-gpu0.rom` and `vbios-gpu1.rom` (the fork
//! project's dumps), and pass without looking otherwise.

use std::format;
use std::vec::Vec;

use super::firmware_info::BootDefaults;
use super::powerplay::{CLASS_BOOT, CLASS_UI_MASK, CLASS_UI_PERFORMANCE, PowerPlay, State};
use super::voltage::{LeakageVoltages, Millivolts};
use super::voltage_objects::{Rail, VoltageObjects};
use crate::atom;
use crate::vbios::Image;

/// A GPU whose leakage register reads the given value and every other register
/// reads zero.
struct Fused(u32);

/// The register (dword index) the `SetVoltage` table reads on this chip to
/// choose a leakage bin.
const LEAKAGE_REGISTER: u32 = 0x5d;

impl atom::Io for Fused {
    fn read(&self, index: u32) -> u32 {
        if index == LEAKAGE_REGISTER { self.0 } else { 0 }
    }

    fn write(&self, _: u32, _: u32) {
        panic!("reading a leakage voltage writes no register");
    }

    fn delay_us(&self, _: u64) {}
}

/// Each GPU: its ROM, its leakage register as read on the machine
/// (2026-11-29), and the voltages the machine ran `0xff01` and `0xff02` at, as
/// the fork measured them.
const GPUS: [(&str, u32, [u16; 2]); 2] = [
    ("vbios-gpu0.rom", 0x2ad2, [893, 1062]),
    ("vbios-gpu1.rom", 0x2d12, [881, 1043]),
];

fn rom(name: &str) -> Option<Image> {
    let dir = std::env::var("AMDGPU_SI_VBIOS_DIR").ok()?;
    let bytes = std::fs::read(format!("{dir}/{name}")).expect("the ROM the variable promises");
    Some(Image::parse(bytes).expect("an AtomBIOS image"))
}

fn levels<V: Copy>(s: &State<V>) -> Vec<(u32, u32, V)> {
    s.levels
        .iter()
        .map(|l| (l.engine.0, l.memory.0, l.vddc))
        .collect()
}

#[test]
fn each_d700s_performance_state_resolves_to_the_voltages_the_machine_ran() {
    for (name, fuse, [low, high]) in GPUS {
        let Some(image) = rom(name) else {
            return;
        };
        let bins = LeakageVoltages::read(&image, &Fused(fuse)).unwrap();
        let boot = BootDefaults::read(&image).unwrap();
        let table = PowerPlay::parse(&image)
            .unwrap()
            .resolve(&bins, &boot)
            .unwrap();
        let performance = table
            .states
            .iter()
            .find(|s| s.class & CLASS_UI_MASK == CLASS_UI_PERFORMANCE)
            .expect("a performance state");
        assert_eq!(
            levels(performance)
                .iter()
                .map(|l| (l.0, l.1, l.2.0))
                .collect::<Vec<_>>(),
            [
                (30_000, 15_000, 825),
                (45_000, 137_000, 881),
                (65_000, 137_000, low),
                (85_000, 137_000, high),
            ],
            "{name}"
        );
        // The core-voltage dependency table is what the fork's fix was for:
        // no virtual ID is left in it, and 650 MHz asks for its own voltage.
        let at_650 = table
            .vddc_on_engine
            .iter()
            .find(|d| d.clock.0 == 65_000)
            .expect("a 650 MHz row");
        assert_eq!(at_650.voltage.0, low, "{name}");
    }
}

/// The leakage value is bits 4 to 13 of the register: with it set so, the
/// `SetVoltage` table answers what the ROM's own leakage objects list, for
/// every row. Two readings of the same ROM, by the interpreter and by the
/// table parser, that must agree. The ID `0xff01` goes with the object of
/// mode `0x11`, and `0xff02` with mode `0x10`.
#[test]
fn the_set_voltage_table_agrees_with_the_roms_leakage_objects() {
    for (name, ..) in GPUS {
        let Some(image) = rom(name) else {
            return;
        };
        let objects = VoltageObjects::new(&image).unwrap();
        for (mode, id) in [(0x11, 0), (0x10, 1)] {
            let rows = objects.leakage_bins(Rail::Vddc, mode).unwrap();
            assert_eq!(rows.len(), 5, "{name}");
            let mut below = 0;
            for row in rows {
                // Both ends of the row's range of leakage values.
                for leakage in [below, row.leakage_limit] {
                    let fuse = u32::from(leakage) << 4;
                    let bins = LeakageVoltages::read(&image, &Fused(fuse)).unwrap();
                    assert_eq!(
                        bins.virtual_level(id),
                        Some(row.level),
                        "{name} mode {mode:#x} leakage {leakage}"
                    );
                }
                below = row.leakage_limit + 1;
            }
        }
    }
}

#[test]
fn each_d700s_limits_boot_values_and_voltage_control() {
    for (name, fuse, _) in GPUS {
        let Some(image) = rom(name) else {
            return;
        };
        let bins = LeakageVoltages::read(&image, &Fused(fuse)).unwrap();
        let boot = BootDefaults::read(&image).unwrap();
        let table = PowerPlay::parse(&image)
            .unwrap()
            .resolve(&bins, &boot)
            .unwrap();
        // The limits the fork project read on the machine: 129 W and 87 W.
        let limits = table.limits.unwrap();
        assert_eq!((limits.tdp, limits.near_tdp), (129, 87), "{name}");
        assert_eq!(limits.tdp_overdrive_percent, 20, "{name}");
        assert_eq!(table.cac_leakage.len(), 4, "{name}");
        assert_eq!(table.phase_limits.len(), 1, "{name}");
        assert_eq!(table.fan.unwrap().temperature_max, 9300, "{name}");
        let state = table
            .states
            .iter()
            .find(|s| s.class & CLASS_BOOT != 0)
            .unwrap();
        assert_eq!(
            levels(state)
                .iter()
                .map(|l| (l.0, l.1, l.2.0))
                .collect::<Vec<_>>(),
            [(boot.engine, boot.memory, boot.vddc.0)],
            "{name}"
        );
        assert_eq!(
            boot,
            BootDefaults {
                engine: 45_000,
                memory: 15_000,
                vddc: Millivolts(881),
                vddci: Millivolts(800),
                mvdd: Millivolts(1350),
            },
            "{name}"
        );

        // The three voltages are set through pins, none over the serial
        // interface.
        let objects = VoltageObjects::new(&image).unwrap();
        let core = objects.gpio(Rail::Vddc).unwrap().unwrap();
        let steps: Vec<u16> = core.settings.iter().map(|s| s.level.0).collect();
        assert_eq!(
            (steps.len(), steps.first(), steps.last()),
            (16, Some(&800), Some(&1156)),
            "{name}: {steps:?}"
        );
        assert!(objects.gpio(Rail::Mvddc).unwrap().is_some(), "{name}");
        assert!(objects.gpio(Rail::Vddci).unwrap().is_some(), "{name}");
        assert_eq!(objects.phases(Rail::Vddc), Ok(None), "{name}");
        assert_eq!(objects.is_svid2(Rail::Vddc), Ok(false), "{name}");
    }
}

/// On a live GPU the leakage table runs before anything is checked, so it
/// may touch nothing but the leakage register: both ROMs' tables stay within
/// that.
#[test]
fn the_leakage_table_reads_only_the_leakage_register() {
    let Ok(dir) = std::env::var("AMDGPU_SI_VBIOS_DIR") else {
        return;
    };
    for (rom, fuse) in [("vbios-gpu0.rom", 0x2ad2), ("vbios-gpu1.rom", 0x2d12)] {
        let image = crate::vbios::Image::parse(std::fs::read(std::format!("{dir}/{rom}")).unwrap())
            .unwrap();
        struct Fuse(u32);
        impl crate::regs::Window for Fuse {
            fn read32(&self, offset: usize) -> u32 {
                assert_eq!(offset, super::LEAKAGE);
                self.0
            }
            fn write32(&self, offset: usize, _: u32) {
                panic!("a write to {offset:#x}");
            }
        }
        let fuse = Fuse(fuse);
        let io = super::leakage_access::LeakageOnly::new(&fuse);
        let bins = super::voltage::LeakageVoltages::read(&image, &io).unwrap();
        assert_eq!(io.refused(), None, "{rom}");
        // And it gives what the answers-anything stub gave.
        let power = super::powerplay::PowerPlay::parse(&image).unwrap();
        let boot = super::firmware_info::BootDefaults::read(&image).unwrap();
        assert!(power.resolve(&bins, &boot).is_ok(), "{rom}");
    }
}
