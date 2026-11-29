// SPDX-License-Identifier: MIT
// Copyright (c) 2026 The AbyssBSD Project

use alloc::vec::Vec;

use super::*;
use crate::si::powerplay::{CLASS_BOOT, Clock10Khz};

fn level(engine: u32, memory: u32, vddc: u16, vddci: u16) -> Level<Millivolts> {
    Level {
        engine: Clock10Khz(engine),
        memory: Clock10Khz(memory),
        vddc: Millivolts(vddc),
        vddci: Millivolts(vddci),
        pcie_gen: 2,
    }
}

fn state(class: u16, levels: &[Level<Millivolts>]) -> State<Millivolts> {
    State {
        class,
        class2: 0,
        caps: 0,
        levels: levels.to_vec(),
    }
}

fn rows(rows: &[(u32, u16)]) -> Vec<Dependency<Millivolts>> {
    rows.iter()
        .map(|(c, v)| Dependency {
            clock: Clock10Khz(*c),
            voltage: Millivolts(*v),
        })
        .collect()
}

/// A table in the D700's shape: a boot state, a performance state of four
/// levels and a battery state, with GPU 0's voltages as resolved.
fn table() -> PowerPlay<Millivolts> {
    let performance = [
        level(30_000, 15_000, 825, 800),
        level(45_000, 137_000, 881, 800),
        level(65_000, 137_000, 893, 800),
        level(85_000, 137_000, 1062, 800),
    ];
    let low = level(30_000, 15_000, 825, 800);
    PowerPlay {
        platform_caps: 0,
        backbias_time_or_hot_pin: 0,
        voltage_time_us: 0,
        thermal_controller: 0,
        fan_pulses_per_turn: 0,
        no_fan: false,
        limits: None,
        cac_leakage: Vec::new(),
        phase_limits: Vec::new(),
        fan: None,
        max_level_vddc: None,
        states: alloc::vec![
            state(CLASS_BOOT, &[level(45_000, 15_000, 881, 800)]),
            state(CLASS_UI_PERFORMANCE, &performance),
            state(CLASS_UI_BATTERY, &[low, low, low]),
        ],
        vddc_on_engine: rows(&[(30_000, 800), (45_000, 880), (65_000, 893), (85_000, 1062)]),
        vddc_on_memory: rows(&[
            (15_000, 800),
            (137_000, 880),
            (137_100, 893),
            (137_200, 1062),
        ]),
        vddci_on_memory: rows(&[
            (15_000, 800),
            (137_000, 801),
            (137_100, 802),
            (137_200, 803),
        ]),
    }
}

const CORE_STEPS: [Millivolts; 4] = [
    Millivolts(800),
    Millivolts(862),
    Millivolts(950),
    Millivolts(1156),
];
const INTERFACE_STEPS: [Millivolts; 1] = [Millivolts(800)];

fn steps() -> VoltageSteps<'static> {
    VoltageSteps {
        core: &CORE_STEPS,
        interface: &INTERFACE_STEPS,
    }
}

fn voltages(p: &Plan) -> Vec<(u32, u32, u16, u16)> {
    p.levels
        .iter()
        .map(|l| (l.engine.0, l.memory.0, l.vddc.0, l.vddci.0))
        .collect()
}

#[test]
fn with_no_display_the_levels_keep_their_own_voltages() {
    let p = plan(&table(), steps(), Displays::Off, Heat::default()).unwrap();
    assert_eq!(p.state, 1);
    assert!(!p.low_only);
    // No level is raised to 900 mV (the display clock's floor), and the
    // memory interface stays at the most the limits allow.
    assert_eq!(
        voltages(&p),
        [
            (30_000, 15_000, 825, 800),
            (45_000, 137_000, 881, 800),
            (65_000, 137_000, 893, 800),
            (85_000, 137_000, 1062, 800),
        ]
    );
}

#[test]
fn either_heat_lands_on_the_battery_state_and_its_lowest_level() {
    for heat in [
        Heat {
            platform_limit: true,
            gpu_too_hot: false,
        },
        Heat {
            platform_limit: false,
            gpu_too_hot: true,
        },
    ] {
        let p = plan(&table(), steps(), Displays::Off, heat).unwrap();
        assert_eq!((p.state, p.low_only), (2, true));
        assert_eq!(voltages(&p), [(30_000, 15_000, 825, 800); 3]);
    }
}

#[test]
fn a_thermal_or_acpi_state_comes_before_the_battery_state() {
    let hot = Heat {
        platform_limit: true,
        gpu_too_hot: false,
    };
    let mut t = table();
    t.states.push(state(CLASS_ACPI, &[level(1, 1, 800, 800)]));
    assert_eq!(plan(&t, steps(), Displays::Off, hot).unwrap().state, 3);
    t.states
        .push(state(CLASS_THERMAL, &[level(1, 1, 800, 800)]));
    assert_eq!(plan(&t, steps(), Displays::Off, hot).unwrap().state, 4);
    // With neither a battery state nor those, the performance state, still
    // held at its lowest level.
    let mut t = table();
    t.states.pop();
    let p = plan(&t, steps(), Displays::Off, hot).unwrap();
    assert_eq!((p.state, p.low_only), (1, true));
}

#[test]
fn a_short_blank_two_displays_or_not_knowing_fixes_the_memory_clock() {
    for displays in [
        Displays::On {
            count: 1,
            blank_us: 449,
        },
        Displays::On {
            count: 2,
            blank_us: 5000,
        },
        Displays::Unknown,
    ] {
        let p = plan(&table(), steps(), displays, Heat::default()).unwrap();
        let memory: Vec<u32> = p.levels.iter().map(|l| l.memory.0).collect();
        assert_eq!(memory, [137_000; 4], "{displays:?}");
        // At that memory clock the lowest level's engine clock is dragged up
        // (more than four memory clocks to one), with the voltage both ask.
        assert_eq!(
            (p.levels[0].engine.0, p.levels[0].vddc.0),
            (34_250, 880),
            "{displays:?}"
        );
    }
    // The Mac Pro's monitor, at 461, is long enough too.
    for blank_us in [450, 461] {
        let one = Displays::On { count: 1, blank_us };
        let p = plan(&table(), steps(), one, Heat::default()).unwrap();
        assert_eq!(p.levels[0].memory.0, 15_000);
    }
}

#[test]
fn a_state_for_one_display_is_passed_over_with_two() {
    let mut t = table();
    let mut single = state(CLASS_UI_PERFORMANCE, &[level(1, 1, 800, 800)]);
    single.caps = SINGLE_DISPLAY_ONLY;
    t.states.insert(1, single);
    let p = plan(&t, steps(), Displays::Off, Heat::default()).unwrap();
    assert_eq!(p.state, 1);
    let two = Displays::On {
        count: 2,
        blank_us: 5000,
    };
    assert_eq!(plan(&t, steps(), two, Heat::default()).unwrap().state, 2);
}

#[test]
fn voltages_too_far_apart_move_the_lower_one_to_a_step() {
    let steps = VoltageSteps {
        core: &CORE_STEPS,
        interface: &[Millivolts(800), Millivolts(950), Millivolts(1000)],
    };
    let planned = |first: Level<Millivolts>, last: Level<Millivolts>| {
        let mut t = table();
        t.vddci_on_memory.clear();
        t.states[1].levels = alloc::vec![first, last];
        let p = plan(&t, steps, Displays::Off, Heat::default()).unwrap();
        (p.levels[0].vddc.0, p.levels[0].vddci.0)
    };
    // A core 300 mV above the interface: the interface goes to the first step
    // within 200 mV of it.
    assert_eq!(
        planned(
            level(30_000, 15_000, 1100, 800),
            level(30_000, 15_000, 1100, 1000)
        ),
        (1100, 950)
    );
    // And an interface far above the core raises the core to a step.
    assert_eq!(
        planned(
            level(30_000, 15_000, 800, 1100),
            level(30_000, 15_000, 1156, 1100)
        ),
        (950, 1100)
    );
}

#[test]
fn a_voltage_short_of_its_row_gets_the_row_or_the_limit() {
    let table = rows(&[(100, 900)]);
    let after = |clock, most, have| {
        let mut v = Millivolts(have);
        at_least(&table, clock, Millivolts(most), &mut v);
        v.0
    };
    assert_eq!(after(50, 1000, 800), 900);
    assert_eq!(after(50, 1000, 950), 950);
    // Short of the row but over the limit: down to the limit.
    assert_eq!(after(50, 850, 870), 850);
    // A clock above every row.
    assert_eq!(after(101, 1000, 800), 1000);
    assert_eq!(after(101, 850, 870), 870);
}

#[test]
fn with_no_performance_state_there_are_no_limits() {
    let mut t = table();
    t.states.remove(1);
    assert_eq!(
        plan(&t, steps(), Displays::Off, Heat::default()),
        Err(Error::NoLimits)
    );
}

/// The two D700s' own video BIOSes (`$AMDGPU_SI_VBIOS_DIR`), against what
/// the fork's kernel on the machine chose, from its diagnostic log
/// (`../abyss-swift-vm/amdgpu-nodisp.log`, 2026-11-27, with the display
/// clock's floor skipped): the same four levels on each GPU. With the floor,
/// that kernel's lowest levels ran at 900 mV or more.
#[test]
fn the_real_roms_plan_what_the_machine_ran_when_they_are_here() {
    use crate::atom;
    use crate::si::firmware_info::BootDefaults;
    use crate::si::voltage::LeakageVoltages;
    use crate::si::voltage_objects::{Rail, VoltageObjects};
    use crate::vbios::Image;

    struct Fuse(u32);
    impl atom::Io for Fuse {
        fn read(&self, index: u32) -> u32 {
            if index == 0x5d { self.0 } else { 0 }
        }
        fn write(&self, _: u32, _: u32) {}
        fn delay_us(&self, _: u64) {}
    }

    let Ok(dir) = std::env::var("AMDGPU_SI_VBIOS_DIR") else {
        return;
    };
    for (name, fuse, third, fourth) in [
        ("vbios-gpu0.rom", 0x2ad2, 893, 1062),
        ("vbios-gpu1.rom", 0x2d12, 881, 1043),
    ] {
        let bytes = std::fs::read(std::format!("{dir}/{name}")).unwrap();
        let image = Image::parse(bytes).unwrap();
        let bins = LeakageVoltages::read(&image, &Fuse(fuse)).unwrap();
        let boot = BootDefaults::read(&image).unwrap();
        let table = PowerPlay::parse(&image)
            .unwrap()
            .resolve(&bins, &boot)
            .unwrap();
        let objects = VoltageObjects::new(&image).unwrap();
        let pins = |rail| -> Vec<Millivolts> {
            let table = objects.gpio(rail).unwrap().unwrap();
            table.settings.iter().map(|s| s.level).collect()
        };
        let (core, interface) = (pins(Rail::Vddc), pins(Rail::Vddci));
        let steps = VoltageSteps {
            core: &core,
            interface: &interface,
        };
        let p = plan(&table, steps, Displays::Off, Heat::default()).unwrap();
        let got: Vec<(u32, u32, u16)> = voltages(&p).iter().map(|v| (v.0, v.1, v.2)).collect();
        assert_eq!(
            got,
            [
                (30_000, 15_000, 825),
                (45_000, 137_000, 881),
                (65_000, 137_000, third),
                (85_000, 137_000, fourth),
            ],
            "{name}"
        );
        assert!(p.levels.iter().all(|l| l.vddci.0 == 800), "{name}: {p:?}");
        // The D700's BIOS has no thermal or ACPI state: the machine's limit
        // gives the 300 MHz battery state, lowest level only.
        let hot = Heat {
            platform_limit: true,
            gpu_too_hot: false,
        };
        let limited = plan(&table, steps, Displays::Off, hot).unwrap();
        assert_eq!(
            table.states[limited.state].class & CLASS_UI_MASK,
            CLASS_UI_BATTERY,
            "{name}"
        );
        assert!(limited.low_only, "{name}");
        let got: Vec<(u32, u32, u16)> =
            voltages(&limited).iter().map(|v| (v.0, v.1, v.2)).collect();
        assert_eq!(got, [(30_000, 15_000, 825); 3], "{name}");
    }
}
