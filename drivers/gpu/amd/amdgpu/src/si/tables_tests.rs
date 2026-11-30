// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project
//! The real-ROM tests compare with the fork's diagnostic log of its fixed
//! kernel on the machine (`../abyss-swift-vm/amdgpu-nodisp.log`,
//! 2026-11-27): the core voltage's pin table, each level's standard voltage,
//! most pulse skip and efficiency ratio, and the three power limits.

use alloc::vec::Vec;

use super::*;
use crate::atom;
use crate::si::firmware_info::BootDefaults;
use crate::si::policy::{self, Displays, Heat, VoltageSteps};
use crate::si::voltage::LeakageVoltages;
use crate::vbios::Image;

#[test]
fn a_voltage_is_written_big_endian_with_its_step() {
    let v = VoltageValue {
        millivolts: 0x0381,
        index: 3,
    };
    assert_eq!(v.bytes(), [0x03, 0x81, 3, 0]);
}

#[test]
fn the_efficiency_ratio_carries_a_one_percent_margin() {
    assert_eq!(efficiency_ratio(863, 863), 1034);
    assert_eq!(efficiency_ratio(881, 863), 992);
    assert_eq!(efficiency_ratio(863, 1025), 1458);
    assert_eq!(efficiency_ratio(0, 863), 0);
    // Past 16 bits.
    assert_eq!(efficiency_ratio(1, 1000), 0);
}

#[test]
fn a_levels_fields_land_where_the_header_puts_them() {
    let value = |millivolts, index| VoltageValue { millivolts, index };
    let voltages = LevelVoltages {
        core: value(0x1111, 1),
        standard: value(0x4444, 4),
        interface: value(0x3333, 3),
        memory: value(0x2222, 2),
    };
    let containment = Containment {
        max_pulse_skip: 0xa1,
        near_tdp_dec: 0xa2,
        above_safe_inc: 0xa3,
        below_safe_inc: 0xa4,
        efficiency: 0xb1b2,
    };
    let mut level = [0u8; layout::LEVEL];
    write_level(&mut level, &voltages, &containment);
    assert_eq!(
        level[84..100],
        [
            0x11, 0x11, 1, 0, 0x22, 0x22, 2, 0, 0x33, 0x33, 3, 0, 0x44, 0x44, 4, 0
        ]
    );
    assert_eq!(
        level[132..144],
        [0xa1, 0, 0, 0, 0, 0xa2, 0xa3, 0xa4, 0, 0, 0xb1, 0xb2]
    );
    // Nothing else is touched.
    assert!(level[..84].iter().chain(&level[100..132]).all(|b| *b == 0));
}

struct Fuse(u32);

impl atom::Io for Fuse {
    fn read(&self, index: u32) -> u32 {
        if index == 0x5d { self.0 } else { 0 }
    }
    fn write(&self, _: u32, _: u32) {}
    fn delay_us(&self, _: u64) {}
}

/// A D700's resolved power table and voltage tables, if its ROM is here.
fn d700(name: &str, fuse: u32) -> Option<(PowerPlay<Millivolts>, VoltageTables)> {
    let dir = std::env::var("AMDGPU_SI_VBIOS_DIR").ok()?;
    let bytes = std::fs::read(std::format!("{dir}/{name}")).unwrap();
    let image = Image::parse(bytes).unwrap();
    let bins = LeakageVoltages::read(&image, &Fuse(fuse)).unwrap();
    let boot = BootDefaults::read(&image).unwrap();
    let power = PowerPlay::parse(&image)
        .unwrap()
        .resolve(&bins, &boot)
        .unwrap();
    let voltages = VoltageTables::read(&VoltageObjects::new(&image).unwrap()).unwrap();
    Some((power, voltages))
}

const GPUS: [(&str, u32, u16); 2] = [
    ("vbios-gpu0.rom", 0x2ad2, 1062),
    ("vbios-gpu1.rom", 0x2d12, 1043),
];

#[test]
fn the_real_roms_core_voltage_table_is_the_one_the_machine_printed() {
    for (name, fuse, highest) in GPUS {
        let Some((power, voltages)) = d700(name, fuse) else {
            return;
        };
        let rows: Vec<(u16, u32)> = voltages
            .core
            .settings
            .iter()
            .map(|s| (s.level.0, s.pins))
            .collect();
        assert_eq!(
            rows,
            [
                (800, 0x0020_2000),
                (825, 0x4020_9880),
                (862, 0x0000_9880),
                (881, 0x4000_9801),
                (893, 0x0020_9801),
                (918, 0x4020_9081),
                (937, 0x4000_9080),
                (950, 0x0020_9080),
                (975, 0x4020_9000),
                (1025, 0x4020_8880),
                (1043, 0x0020_8881),
                (1062, 0x0000_8880),
                (1081, 0x4000_8801),
                (1100, 0x0020_8800),
                (1118, 0x4020_8081),
                (1156, 0x0000_8081),
            ],
            "{name}"
        );
        assert_eq!(voltages.core.mask, 0x4020_b881, "{name}");
        // The log's "max table", and that voltage's step.
        assert_eq!(power.max_level_vddc, Some(Millivolts(highest)), "{name}");
        let mut table = StateTable::default();
        voltages.write(&mut table, Millivolts(highest));
        let index = usize::from(table.0[layout::MAX_VDDC_INDEX]);
        assert_eq!(voltages.core.settings[index].level.0, highest, "{name}");
        let word = |at: usize| u32::from_be_bytes(table.0[at..at + 4].try_into().unwrap());
        assert_eq!(word(layout::PIN_MASKS), 0x4020_b881, "{name}");
        // The other two: one memory interface step, two memory steps.
        let rows = |t: &PinTable| {
            let rows = t.settings.iter().map(|s| (s.level.0, s.pins));
            (t.mask, rows.collect::<Vec<_>>())
        };
        assert_eq!(
            rows(&voltages.interface),
            (0x1_0000, alloc::vec![(800, 0x1_0000)]),
            "{name}"
        );
        assert_eq!(
            rows(&voltages.memory),
            (0x10_0000, alloc::vec![(1350, 0x10_0000), (1500, 0)]),
            "{name}"
        );
        assert_eq!(word(layout::PIN_MASKS + 4 * MASK_VDDCI), 0x1_0000, "{name}");
        assert_eq!(word(layout::PIN_MASKS + 4 * MASK_MVDD), 0x10_0000, "{name}");
        // The first row is all three tables' first rows together.
        assert_eq!(word(layout::LOW_PINS), 0x0031_2000, "{name}");
        // The last core row has no other voltage's pins in it.
        assert_eq!(word(layout::LOW_PINS + 4 * 15), 0x0000_8081, "{name}");
    }
}

#[test]
fn the_real_roms_containment_values_are_the_ones_the_machine_computed() {
    for ((name, fuse, highest), second) in GPUS.into_iter().zip([893, 881]) {
        let Some((power, voltages)) = d700(name, fuse) else {
            return;
        };
        let pins = |t: &PinTable| t.settings.iter().map(|s| s.level).collect::<Vec<_>>();
        let (core, interface) = (pins(&voltages.core), pins(&voltages.interface));
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        let plan = policy::plan(&power, steps, Displays::Off, Heat::default()).unwrap();
        // (core step, standard voltage) of the four levels. 825 mV takes the
        // 880 mV row's standard voltage, and 881 mV the 893 mV row's.
        let values: Vec<(u16, u16)> = plan
            .levels
            .iter()
            .map(|l| {
                let v = voltages.level(&power, l).unwrap();
                (v.core.millivolts, v.standard.millivolts)
            })
            .collect();
        // GPU 1's 881 mV has a row of its own (the third), also 863.
        assert_eq!(
            values,
            [(825, 881), (881, 863), (second, 863), (highest, 1025)],
            "{name}"
        );
        let contained = containment(&voltages, &power, &plan.levels).unwrap();
        let got: Vec<(u8, u16)> = contained
            .iter()
            .map(|c| (c.max_pulse_skip, c.efficiency))
            .collect();
        assert_eq!(got, [(0, 0), (85, 992), (80, 1034), (62, 1458)], "{name}");
        // "smc TDP 129000 near 87000 safe 69000".
        assert_eq!(
            PowerLimits::read(&power),
            Ok(PowerLimits {
                limit: 129_000,
                near_limit: 87_000,
                safe_limit: 69_000
            }),
            "{name}"
        );
    }
}

/// The log's other switch, to three levels all at 650 MHz and 893 mV: nothing
/// may be skipped, and each takes the power of the one below.
#[test]
fn levels_of_one_clock_skip_nothing() {
    let Some((power, voltages)) = d700("vbios-gpu0.rom", 0x2ad2) else {
        return;
    };
    let level = crate::si::powerplay::Level {
        engine: Clock10Khz(65_000),
        memory: Clock10Khz(137_000),
        vddc: Millivolts(893),
        vddci: Millivolts(800),
        pcie_gen: 2,
    };
    let got = containment(&voltages, &power, &[level; 3]).unwrap();
    let got: Vec<(u8, u16)> = got
        .iter()
        .map(|c| (c.max_pulse_skip, c.efficiency))
        .collect();
    assert_eq!(got, [(0, 0), (0, 1034), (0, 1034)]);
}
