// SPDX-License-Identifier: BSD-2-Clause
//! `cargo xtask syscallgen`: regenerate lib/base/abi's syscall tables from
//! FreeBSD's `syscalls.master`.
//!
//! The list is FreeBSD 15.1's, kept in the tree (`tools/syscallgen/
//! freebsd-15.1.0`): the ABI target is 15.x (ADR-0004), and `../freebsd-src`
//! is 16.0-CURRENT, whose capability mode allows calls that its code checks
//! further and ours does not. So the check needs no FreeBSD tree, on any
//! host. `--src DIR` reads another tree's list, to see what it would change.

use std::fs;
use std::path::PathBuf;

use crate::cli::Args;
use crate::codegen;
use crate::util::{self, Result};

const OUTPUT: &str = "lib/base/abi/src/syscall/generated.rs";
/// FreeBSD's list as the tree keeps it, and what the table says of it.
const MASTER: &str = "tools/syscallgen/freebsd-15.1.0/syscalls.master";
const PROVENANCE: &str = "FreeBSD release/15.1.0 sys/kern/syscalls.master";

pub(crate) fn cmd(mut args: Args) -> Result<()> {
    let src = args.take_value("--src")?.map(PathBuf::from);
    let check = args.take_flag("--check");
    args.finish()?;
    run(src, check)
}

/// Fails if the table is not what the tree's list generates (the unit
/// tier runs this).
pub(crate) fn check() -> Result<()> {
    run(None, true)
}

fn run(src: Option<PathBuf>, check: bool) -> Result<()> {
    let (master, provenance) = match src {
        Some(dir) => (
            dir.join("sys/kern/syscalls.master"),
            format!(
                "freebsd-src sys/kern/syscalls.master @ {}",
                codegen::revision(&dir)
            ),
        ),
        None => (util::root().join(MASTER), PROVENANCE.to_owned()),
    };
    let text = fs::read_to_string(&master).map_err(|e| format!("{}: {e}", master.display()))?;
    let entries = syscallgen::parse(&text).map_err(|e| e.to_string())?;
    let rendered = syscallgen::render(&entries, &provenance).map_err(|e| e.to_string())?;
    let formatted = codegen::rustfmt("syscallgen", &rendered)?;

    let out = util::root().join(OUTPUT);
    let live = entries.iter().filter(|e| e.kind.is_live()).count();
    if check {
        let current = fs::read_to_string(&out).unwrap_or_default();
        if current != formatted {
            return Err(format!("{OUTPUT} is stale; run `cargo xtask syscallgen`").into());
        }
        println!(
            "syscallgen: {OUTPUT} is up to date ({} slots, {live} live)",
            entries.len()
        );
    } else {
        fs::write(&out, formatted)?;
        println!(
            "syscallgen: wrote {OUTPUT} ({} slots, {live} live, from {provenance})",
            entries.len()
        );
    }
    Ok(())
}
