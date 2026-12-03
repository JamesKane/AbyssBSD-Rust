// SPDX-License-Identifier: BSD-2-Clause
//! Mitigations for speculative execution, with FreeBSD 15.1's defaults,
//! tunables, and sysctls (`sys/x86/x86/cpu_machdep.c`,
//! `sys/amd64/amd64/initcpu.c`, `sys/arm64/arm64/spec_workaround.c`).
//! What stock applies on each reference machine, and what is not here,
//! is in docs/HARDENING.md.
//!
//! amd64: FreeBSD leaves IBRS off (`hw.ibrs_disable=1`), and with SMEP
//! then flushes the return stack buffer on every context switch
//! (`initializecpu`: "we only need to flush RSB (by default) on context
//! switches, to prevent cross-process ret2spec attacks").
//!
//! arm64: FreeBSD's two workarounds are calls into the firmware, for
//! processors older than the reference board's (Cortex-A57, A72, A73,
//! A75, ThunderX2) and for firmware that offers `SMCCC_ARCH_WORKAROUND_2`;
//! neither is here.

#[cfg(target_arch = "x86_64")]
use alloc::boxed::Box;

use sched::Sleepable;
use sysctl::Number;
#[cfg(target_arch = "x86_64")]
use sysctl::Value;

/// Sets the defaults and adds the sysctls. On the boot CPU, once the
/// loader's environment can be read.
pub(crate) fn init(s: &Sleepable) {
    #[cfg(target_arch = "x86_64")]
    {
        // `initializecpu`: the tunable, if set, decides; if not, the
        // flush is on where SMEP is and IBRS is off (it always is here).
        let on = match crate::boot::value("machdep.mitigations.cpu_flush_rsb_ctxsw") {
            Some(v) => v.trim().parse::<i32>().is_ok_and(|v| v != 0),
            None => crate::arch::user::has_smep(),
        };
        crate::arch::context::set_flush_rsb_ctxsw(on);
    }
    crate::sysctl::with(s, |t| {
        let md = t.child(t.root(), "machdep").expect("machdep node");
        // `kern_mib.c`: the node is there on every architecture.
        let m = t
            .add_node(
                md,
                Number::Auto,
                "mitigations",
                "Machine dependent platform mitigations.",
            )
            .expect("machdep.mitigations");
        #[cfg(target_arch = "x86_64")]
        t.add_writable(
            m,
            Number::Auto,
            "flush_rsb_ctxsw",
            "Flush Return Stack Buffer on context switch",
            0,
            Value::Int(Box::new(|| {
                i32::from(crate::arch::context::flush_rsb_ctxsw())
            })),
            sysctl::int_writer(|v| {
                crate::arch::context::set_flush_rsb_ctxsw(v != 0);
                Ok(())
            }),
        )
        .expect("machdep.mitigations.flush_rsb_ctxsw");
        // What is not done reads as FreeBSD says it when it is off.
        #[cfg(target_arch = "x86_64")]
        {
            const IBRS: &str = "Indirect Branch Restricted Speculation active";
            let ibrs = t
                .add_node(m, Number::Auto, "ibrs", IBRS)
                .expect("machdep.mitigations.ibrs");
            t.add_value(ibrs, Number::Auto, "active", IBRS, Value::int(0))
                .expect("machdep.mitigations.ibrs.active");
            let hw = t.child(t.root(), "hw").expect("hw node");
            t.add_value(hw, Number::Auto, "ibrs_active", IBRS, Value::int(0))
                .expect("hw.ibrs_active");
            let vm = t.child(t.root(), "vm").expect("vm node");
            let pmap = match t.child(vm, "pmap") {
                Some(n) => n,
                None => t
                    .add_node(vm, Number::Auto, "pmap", "VM/pmap parameters")
                    .expect("vm.pmap"),
            };
            t.add_value(
                pmap,
                Number::Auto,
                "pti",
                "Page Table Isolation enabled",
                Value::int(0),
            )
            .expect("vm.pmap.pti");
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = m;
    });
}
