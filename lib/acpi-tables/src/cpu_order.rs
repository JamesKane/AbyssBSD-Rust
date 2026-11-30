// SPDX-License-Identifier: BSD-2-Clause
//! The order in which FreeBSD/amd64 numbers CPUs, which is not the MADT's:
//! `topo_probe` builds a tree of the CPUs in ascending APIC ID order and
//! then, at each level, rotates the boot CPU's node to the front
//! (`topo_promote_child`: the node and those after it, then those before);
//! `assign_cpu_ids` numbers them by walking it. So a core's threads are
//! numbered together, and the boot CPU is 0.
//!
//! The levels here are the package, the core, and the thread. FreeBSD also
//! has one for each cache shared by part of a package; it changes the
//! order only when the boot CPU is not in its package's first such group.

use core::cmp::Ordering;

/// Sorts `ids`, the APIC IDs of the CPUs to be numbered (the boot CPU's,
/// `boot`, among them), into CPU number order. `core_shift` and
/// `package_shift` are how far an APIC ID is shifted right to give its core
/// and its package (CPUID leaf 0xB or 0x1F).
pub fn freebsd_amd64_order(ids: &mut [u32], boot: u32, core_shift: u32, package_shift: u32) {
    ids.sort_unstable_by(|&a, &b| compare(a, b, boot, [package_shift, core_shift, 0]));
}

fn compare(a: u32, b: u32, boot: u32, shifts: [u32; 3]) -> Ordering {
    // Whether the levels above this one are the boot CPU's: only the
    // children of its nodes are rotated.
    let mut on_boot_path = true;
    for shift in shifts {
        let node = |id: u32| id.checked_shr(shift).unwrap_or(0);
        let (na, nb, nboot) = (node(a), node(b), node(boot));
        // Among the rotated, those before the boot CPU's node come last.
        let key = |n: u32| (on_boot_path && n < nboot, n);
        match key(na).cmp(&key(nb)) {
            Ordering::Equal => on_boot_path &= na == nboot,
            unequal => return unequal,
        }
    }
    Ordering::Equal
}
