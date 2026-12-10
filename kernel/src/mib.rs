// SPDX-License-Identifier: BSD-2-Clause
//! Small nodes `rc` and the base's programs read at boot, each where
//! FreeBSD keeps it: `user.localbase` (`kern_mib.c`), `kern.module_path`
//! (`kern_linker.c`), `vfs.root_mount_hold` (`vfs_mountroot.c`), and
//! `debug.bootverbose` (`kern_mib.c`), `kern.boottrace`
//! (`kern_boottrace.c`), which is off unless the loader
//! enables it, as in GENERIC, so what init and `rc` trace is dropped.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use abi::fcntl::PATH_MAX;
use abi::sysctl::ctlflag;
use sched::Sleepable;
use sync::SpinLock;
use sysctl::{Number, Value};

/// `USER_LOCALBASE`: `user.localbase`'s number, which `sendmail` uses.
const USER_LOCALBASE_OID: i32 = 21;

/// `_PATH_LOCALBASE`.
const LOCALBASE: &[u8] = b"/usr/local";

/// The module path FreeBSD's loader hands the kernel: the kernel's own
/// directory, then `loader.conf`'s `module_path`.
const MODULE_PATH: &[u8] =
    b"/boot/kernel;/boot/modules;/boot/firmware;/boot/dtb;/boot/dtb/overlays";

/// `MAXPATHLEN` for `kern.module_path` (`linker_path`).
static MODULE: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());
/// `user.localbase`.
static USER_LOCALBASE: SpinLock<Vec<u8>> = SpinLock::new(Vec::new());
/// `kern.boottrace.shutdown_trace`.
static SHUTDOWN_TRACE: AtomicBool = AtomicBool::new(false);
/// `kern.boottrace.shutdown_trace_threshold`.
static SHUTDOWN_THRESHOLD: AtomicI32 = AtomicI32::new(0);

pub(crate) fn sysctl_init(s: &Sleepable) {
    *MODULE.lock() = crate::kenv::get(b"module_path").unwrap_or_else(|| MODULE_PATH.to_vec());
    *USER_LOCALBASE.lock() = LOCALBASE.to_vec();
    crate::sysctl::with(s, |t| {
        let root = t.root();
        let kern = t.child(root, "kern").expect("kern node");
        let user = t.child(root, "user").expect("user node");
        let vfs = t.child(root, "vfs").expect("vfs node");
        let string = |t: &mut sysctl::Tree,
                      parent,
                      number: Number,
                      name: &str,
                      descr: &str,
                      v: &'static SpinLock<Vec<u8>>| {
            t.add_writable(
                parent,
                number,
                name,
                descr,
                0,
                Value::ByteStr(Box::new(move |out| out.extend_from_slice(&v.lock()))),
                sysctl::str_writer(PATH_MAX, move |b| {
                    *v.lock() = b.to_vec();
                    Ok(())
                }),
            )
            .expect("string node");
        };
        string(
            t,
            user,
            Number::Fixed(USER_LOCALBASE_OID),
            "localbase",
            "Prefix used to install and locate add-on packages",
            &USER_LOCALBASE,
        );
        string(
            t,
            kern,
            Number::Auto,
            "module_path",
            "module load search path",
            &MODULE,
        );
        // `debug.bootverbose` (`kern_mib.c`), from the loader's
        // `boot_verbose`.
        let debug = t
            .child(root, "debug")
            .or_else(|| t.add_node(root, Number::Auto, "debug", "Debugging").ok())
            .expect("debug node");
        t.add_writable(
            debug,
            Number::Auto,
            "bootverbose",
            "Control the output of verbose kernel messages",
            0,
            Value::Int(Box::new(|| i32::from(bus::bootverbose()))),
            sysctl::int_writer(|n| {
                bus::set_bootverbose(n != 0);
                Ok(())
            }),
        )
        .expect("debug.bootverbose");
        // `debug.kdb.panic` (`kdb_sysctl_panic`): writing a nonzero value panics, which is how a
        // dump is tried on a machine. FreeBSD marks it secure: not at an elevated securelevel.
        let kdb = t
            .add_node(debug, Number::Auto, "kdb", "KDB settings")
            .expect("debug.kdb");
        t.add_writable(
            kdb,
            Number::Auto,
            "panic",
            "Set to panic the kernel",
            abi::sysctl::ctlflag::SECURE,
            Value::Int(Box::new(|| 0)),
            sysctl::int_writer(|n| {
                if n != 0 {
                    panic!("kdb_sysctl_panic");
                }
                Ok(())
            }),
        )
        .expect("debug.kdb.panic");
        // `debug.minidump`: FreeBSD's default is 1, and `dumpon`'s `check_size` refuses a device
        // smaller than RAM unless it is. The only dump is a text dump, whose size does not depend
        // on it (docs/DUMP.md §3).
        static MINIDUMP: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(1);
        t.add_writable(
            debug,
            Number::Auto,
            "minidump",
            "Enable mini crash dumps",
            abi::sysctl::ctlflag::TUN,
            Value::Int(Box::new(|| {
                MINIDUMP.load(core::sync::atomic::Ordering::Relaxed)
            })),
            sysctl::int_writer(|n| {
                MINIDUMP.store(n, core::sync::atomic::Ordering::Relaxed);
                Ok(())
            }),
        )
        .expect("debug.minidump");
        // USB's buses hold it while they find what the boot has plugged
        // in, which can outlast the root's mount.
        t.add_value(
            vfs,
            Number::Auto,
            "root_mount_hold",
            "List of root mount hold tokens",
            Value::Str(Box::new(bus::root_mount_holders)),
        )
        .expect("vfs.root_mount_hold");

        // `dumpon -l` reads the dump device's name here (kern_shutdown.c).
        let sd = t
            .add_node(kern, Number::Auto, "shutdown", "Shutdown environment")
            .expect("kern.shutdown");
        t.add_value(
            sd,
            Number::Auto,
            "dumpdevname",
            "Device(s) for kernel dumps",
            Value::Str(Box::new(|out: &mut alloc::string::String| {
                out.push_str(&storage::dump::device_name());
            })),
        )
        .expect("kern.shutdown.dumpdevname");

        let bt = t
            .add_node(kern, Number::Auto, "boottrace", "boottrace statistics")
            .expect("kern.boottrace");
        t.add_value(
            bt,
            Number::Auto,
            "log",
            "Print a log of the boottrace trace data",
            Value::text(""),
        )
        .expect("kern.boottrace.log");
        if let Some(log) = t.child(bt, "log") {
            t.set_flags(log, ctlflag::SKIP);
        }
        // Write-only events, dropped while tracing is off.
        for (name, descr) in [
            ("boottrace", "Capture a boot-time trace event"),
            ("runtrace", "Capture a run-time trace event"),
            ("shuttrace", "Capture a shutdown-time trace event"),
        ] {
            t.add_writable(
                bt,
                Number::Auto,
                name,
                descr,
                0,
                Value::text(""),
                Arc::new(|_| Ok(())),
            )
            .expect("kern.boottrace event");
        }
        t.add_writable(
            bt,
            Number::Auto,
            "reset",
            "Reset run-time tracing table",
            0,
            Value::int(0),
            Arc::new(|_| Ok(())),
        )
        .expect("kern.boottrace.reset");
        t.add_value(
            bt,
            Number::Auto,
            "enabled",
            "Boot-time and shutdown-time tracing enabled",
            Value::U8(Box::new(|| 0)),
        )
        .expect("kern.boottrace.enabled");
        t.add_writable(
            bt,
            Number::Auto,
            "shutdown_trace",
            "Enable kernel shutdown tracing to the console",
            0,
            Value::U8(Box::new(|| {
                u8::from(SHUTDOWN_TRACE.load(Ordering::Relaxed))
            })),
            sysctl::u8_writer(|v| {
                SHUTDOWN_TRACE.store(v != 0, Ordering::Relaxed);
                Ok(())
            }),
        )
        .expect("kern.boottrace.shutdown_trace");
        t.add_writable(
            bt,
            Number::Auto,
            "shutdown_trace_threshold",
            "Tracing threshold (ms) below which tracing is ignored",
            0,
            Value::Int(Box::new(|| SHUTDOWN_THRESHOLD.load(Ordering::Relaxed))),
            sysctl::int_writer(|v| {
                SHUTDOWN_THRESHOLD.store(v, Ordering::Relaxed);
                Ok(())
            }),
        )
        .expect("kern.boottrace.shutdown_trace_threshold");
        // No table while tracing is off.
        t.add_value(
            bt,
            Number::Auto,
            "table_size",
            "Boot-time tracing table size",
            Value::Uint(Box::new(|| 0)),
        )
        .expect("kern.boottrace.table_size");
    });
}
