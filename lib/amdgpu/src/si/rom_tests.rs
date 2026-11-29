// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The Mac Pro's own two video BIOSes. They are AMD's and Apple's, so they are
//! not in the repository: these tests run when `AMDGPU_SI_VBIOS_DIR` names a
//! directory holding `vbios-gpu0.rom` and `vbios-gpu1.rom` (the fork
//! project's dumps), and pass without looking otherwise.

use std::format;
use std::vec::Vec;

use super::powerplay::{CLASS_UI_MASK, CLASS_UI_PERFORMANCE, PowerPlay, State};
use super::voltage::LeakageVoltages;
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

/// Each GPU: its ROM, a value of the leakage register, and the voltages the
/// machine then ran `0xff01` and `0xff02` at, as the fork measured them. The
/// register's own value was not captured: these are values in the range that
/// selects the measured bin, found by running the table.
const GPUS: [(&str, u32, [u16; 2]); 2] = [
    ("vbios-gpu0.rom", 0x2900, [893, 1062]),
    ("vbios-gpu1.rom", 0x2c00, [881, 1043]),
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
        let table = PowerPlay::parse(&image).unwrap().resolve(&bins).unwrap();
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
