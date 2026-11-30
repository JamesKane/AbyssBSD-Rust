// SPDX-License-Identifier: BSD-2-Clause

extern crate std;
use std::vec::Vec;

use crate::Sdt;
use crate::cpu_order::freebsd_amd64_order;
use crate::madt::{self, HwId};
use crate::testutil::Mem;

/// The X870E's MADT lists the first thread of each core and then the second
/// ones; stock FreeBSD 15.1 numbers them by APIC ID
/// (`tests/corpus/x870e/freebsd/cpu-apicid.txt`).
#[test]
fn x870e_numbers_as_stock_freebsd() {
    let m = Mem(include_bytes!("../../../../../tests/corpus/acpi/x870e/apic.dat").to_vec());
    let table = Sdt::read(&&m, 0).unwrap();
    let madt = madt::parse(&table).unwrap();
    let mut ids: Vec<u32> = madt
        .cpus()
        .filter(|c| c.enabled)
        .filter_map(|c| match c.hw_id {
            HwId::Apic(a) => Some(a),
            _ => None,
        })
        .collect();
    let stock: Vec<u32> = include_str!("../../../../../tests/corpus/x870e/freebsd/cpu-apicid.txt")
        .lines()
        .map(|l| l.split_whitespace().nth(3).unwrap().parse().unwrap())
        .collect();
    assert_eq!(stock.len(), 24);
    assert_ne!(ids, stock, "the MADT's own order differs");
    // Zen 4's leaf 0xB: one bit of thread, six more to the package.
    freebsd_amd64_order(&mut ids, 0, 1, 7);
    assert_eq!(ids, stock);
}

#[test]
fn boot_cpu_that_is_not_the_lowest_rotates_each_level() {
    // Two packages of three cores of two threads: shift 1 to the core,
    // 3 to the package.
    let mut ids: Vec<u32> = Vec::from([13, 0, 1, 2, 3, 4, 5, 8, 9, 10, 11, 12]);
    freebsd_amd64_order(&mut ids, 11, 1, 3);
    // The boot CPU's package, from its core on and from its thread on;
    // the other cores of that package and the other package in order from
    // there, their own threads ascending.
    assert_eq!(ids, [11, 10, 12, 13, 8, 9, 0, 1, 2, 3, 4, 5]);
}

#[test]
fn boot_cpu_zero_is_plain_apic_id_order() {
    let mut ids: Vec<u32> = Vec::from([16, 2, 0, 17, 1, 3]);
    freebsd_amd64_order(&mut ids, 0, 1, 7);
    assert_eq!(ids, [0, 1, 2, 3, 16, 17]);
}
