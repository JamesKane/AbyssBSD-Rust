// SPDX-License-Identifier: BSD-2-Clause
//! Suite `p11`: self-hosting (docs/PERFORMANCE.md §5, tests/perf/README.md).
//!
//! Both sides boot the same disk: FreeBSD's release image, grown, with the
//! server's pinned Rust toolchain in `/opt/rust` and the release's sources in
//! `/usr/src`. AbyssBSD's copy differs only in the loader, its boot options,
//! and `/boot/kernel/kernel`. Every boot starts from a fresh copy, so no run
//! sees what another left behind.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::{Dirs, doas, install_files, mounted_root, parse};
use crate::arch::Arch;
use crate::base::RELEASE;
use crate::build;
use crate::qemu::{Vm, Vmm};
use crate::util::{self, Result};

/// Bumped whenever [`prepare`] changes what it writes.
const PREP_VERSION: &str = "1";
/// The disk's size: the toolchain, FreeBSD's sources and objects, and our
/// tree and its targets.
const DISK_SIZE: &str = "48g";
/// The build boot's memory: enough that neither side's build swaps.
const BUILD_MEM: &str = "8G";
/// The swap boot's memory, and its swap disk.
const SWAP_MEM: &str = "2G";
const SWAP_DISK: u64 = 8 << 30;
/// The scratch disk the journaled file system is made on.
const SCRATCH_DISK: u64 = 8 << 30;

/// The parts of the suite, each runnable alone as `p11.<part>`.
const BUILD_BOOT: [&str; 3] = ["build", "kbuild", "suj"];
const SWAP_PART: &str = "swap";

/// Whether `suite` is this one or a part of it.
pub(super) fn is(suite: &str) -> bool {
    suite == "p11"
        || suite
            .strip_prefix("p11.")
            .is_some_and(|p| p == SWAP_PART || BUILD_BOOT.contains(&p))
}

/// The guests' script, run once root has logged in, with the parts to run
/// as its arguments.
const SCRIPT: &str = "#!/bin/sh\n\
    rm -f /tmp/ubench /tmp/tree.tar\n\
    cp /mnt/ubench /mnt/tree.tar /tmp/\n\
    case \"$*\" in *build*) mkdir -p /root/abyss && tar -xf /mnt/abyss.tar -C /root/abyss || exit 1 ;; esac\n\
    umount /mnt\n\
    sync\n\
    sysctl vm.pmap.pti hw.ibrs_active hw.mds_disable_state\n\
    for irq in $(vmstat -ai | awk '/virtio_pci/ { sub(/^irq/, \"\", $1); sub(/:$/, \"\", $1); print $1 }'); do\n\
    \tcpuset -l 0 -x \"$irq\"\n\
    done\n\
    export HOME=/root PATH=/opt/rust/bin:/sbin:/bin:/usr/sbin:/usr/bin\n\
    /tmp/ubench p11 \"$@\"\n\
    shutdown -p now\n";

/// What the bench disk carries for this suite beside `ubench` and the
/// tree: the script, and the sources of the revision under test.
pub(super) fn bench_files(dir: &Path) -> Result<()> {
    fs::write(dir.join("run.sh"), SCRIPT)?;
    let root = util::root();
    let mut entries = Vec::new();
    for e in fs::read_dir(&root)? {
        let name = e?.file_name().to_string_lossy().into_owned();
        // Not what a build makes, nor history.
        if !["target", "build", ".git", ".claude"].contains(&name.as_str()) {
            entries.push(name);
        }
    }
    entries.sort();
    util::run(
        Command::new("tar")
            .arg("-cf")
            .arg(dir.join("abyss.tar"))
            .arg("-C")
            .arg(&root)
            .args(&entries),
    )
}

/// Memory disk `md`'s partition of GPT type `kind`, with its index.
fn partition(md: &str, kind: &str) -> Result<(String, String)> {
    let table = util::output(Command::new("gpart").args(["show", "-p", md]))?;
    table
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .find(|f| f.get(3) == Some(&kind))
        .and_then(|f| {
            let name = (*f.get(2)?).to_owned();
            let index = name.rsplit_once('p')?.1.to_owned();
            Some((name, index))
        })
        .ok_or_else(|| format!("no {kind} partition on {md}").into())
}

/// Runs `f` on memory disk `md` attached to `img`.
fn with_md(img: &Path, f: impl FnOnce(&str) -> Result<()>) -> Result<()> {
    let md = doas(&[
        "mdconfig",
        "-a",
        "-t",
        "vnode",
        "-f",
        &img.to_string_lossy(),
    ])?;
    let md = md.trim().to_owned();
    let result = f(&md);
    let _ = doas(&["mdconfig", "-d", "-u", &md]);
    result
}

/// FreeBSD's side of the suite, kept until [`PREP_VERSION`] or the
/// toolchain changes.
pub(super) fn prepare(dirs: &Dirs) -> Result<PathBuf> {
    let sysroot = util::output(Command::new("rustc").args(["--print", "sysroot"]))?;
    let sysroot = sysroot.trim();
    let img = dirs.perf.join(format!("freebsd-{RELEASE}-p11.img"));
    let stamp = img.with_extension("img.prepared");
    let version = format!("{PREP_VERSION} {sysroot}");
    if img.exists() && fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == version) {
        return Ok(img);
    }
    let (base, _) = super::freebsd_multiuser_image(Arch::X86_64)?;
    let txz = dirs.dist.join("src.txz");
    super::verify(&txz, "src.txz", &dirs.dist.join("MANIFEST"))?;
    eprintln!("xtask: perf: preparing {}", img.display());
    let tmp = img.with_extension("img.tmp");
    util::run(Command::new("cp").arg(&base).arg(&tmp))?;
    util::run(Command::new("truncate").args(["-s", DISK_SIZE]).arg(&tmp))?;
    with_md(&tmp, |md| {
        // The root is the last partition: grow it, and its file system.
        doas(&["gpart", "recover", md])?;
        let (part, index) = partition(md, "freebsd-ufs")?;
        doas(&["gpart", "resize", "-i", &index, md])?;
        doas(&["growfs", "-y", &format!("/dev/{part}")])?;
        Ok(())
    })?;
    mounted_root(&tmp, &dirs.perf.join("mnt"), |mnt| {
        let opt = mnt.join("opt");
        doas(&["mkdir", "-p", &opt.to_string_lossy()])?;
        doas(&["cp", "-a", sysroot, &opt.join("rust").to_string_lossy()])?;
        doas(&[
            "tar",
            "-xf",
            &txz.to_string_lossy(),
            "-C",
            &mnt.to_string_lossy(),
        ])?;
        let conf = mnt.join("boot/loader.conf.local");
        let loader = fs::read_to_string(&conf)? + "vm.pmap.pti=\"0\"\n";
        install_files(
            mnt,
            &[("boot/loader.conf.local", 0o644, loader.into_bytes())],
        )
    })?;
    fs::rename(&tmp, &img)?;
    fs::write(&stamp, version)?;
    Ok(img)
}

/// AbyssBSD's side: `freebsd` with our loader, boot options, and kernel,
/// in `out`.
pub(super) fn abyss_image(
    freebsd: &Path,
    out: &Path,
    opts: build::Options,
    cmdline: &str,
) -> Result<PathBuf> {
    let images = build::all(Arch::X86_64, opts)?;
    let img = out.join("abyss-p11.img");
    util::run(Command::new("cp").arg(freebsd).arg(&img))?;
    let mnt = out.join("mnt");
    mounted_root(&img, &mnt, |mnt| {
        let kernel = fs::read(&images.kernel)?;
        install_files(mnt, &[("boot/kernel/kernel", 0o555, kernel)])
    })?;
    let options = out.join("CMDLINE");
    fs::write(&options, cmdline)?;
    with_md(&img, |md| {
        let (part, _) = partition(md, "efi")?;
        let at = |p: &str| mnt.join(p).to_string_lossy().into_owned();
        doas(&[
            "mount",
            "-t",
            "msdosfs",
            &format!("/dev/{part}"),
            &mnt.to_string_lossy(),
        ])?;
        let copied = (|| -> Result<()> {
            doas(&["mkdir", "-p", &at("EFI/BOOT"), &at("EFI/ABYSS")])?;
            doas(&[
                "cp",
                &images.loader.to_string_lossy(),
                &at("EFI/BOOT/BOOTX64.EFI"),
            ])?;
            doas(&["cp", &options.to_string_lossy(), &at("EFI/ABYSS/CMDLINE")])?;
            Ok(())
        })();
        doas(&["umount", &mnt.to_string_lossy()])?;
        copied
    })?;
    Ok(img)
}

/// One run of the suite on `disk`: a boot for the builds and the journaled
/// file system, and one with little memory for swapping.
pub(super) fn run_one(
    disk: &Path,
    bench_disk: &Path,
    log: &Path,
) -> Result<Vec<(String, f64, String)>> {
    let suite = fs::read_to_string(bench_disk.with_file_name("bench-disk").join("suite"))?;
    let only = suite.strip_prefix("p11.");
    let parts: Vec<&str> = BUILD_BOOT
        .into_iter()
        .filter(|p| only.is_none_or(|o| o == *p))
        .collect();
    let mut results = Vec::new();
    if !parts.is_empty() {
        let other = ("nvme", SCRATCH_DISK);
        results.extend(boot(disk, bench_disk, log, BUILD_MEM, other, &parts)?);
    }
    if only.is_none_or(|o| o == SWAP_PART) {
        let log = log.with_extension("swap.log");
        let other = ("virtio-blk", SWAP_DISK);
        results.extend(boot(disk, bench_disk, &log, SWAP_MEM, other, &[SWAP_PART])?);
    }
    Ok(results)
}

/// Boots a fresh copy of `disk` with `mem` and one more disk of `other`'s
/// kind and size, runs `parts`, and returns their results.
fn boot(
    disk: &Path,
    bench_disk: &Path,
    log: &Path,
    mem: &str,
    other: (&str, u64),
    parts: &[&str],
) -> Result<Vec<(String, f64, String)>> {
    let work = log.with_extension("img");
    let second = log.with_extension("disk");
    util::run(Command::new("cp").arg(disk).arg(&work))?;
    fs::File::create(&second)?.set_len(other.1)?;
    let vm = Vm {
        smp: 8,
        mem: mem.into(),
        nvme: true,
        extra_disk: Some(bench_disk.to_path_buf()),
        devices: vec![format!("5,{},{}", other.0, second.display())],
        pin: true,
        ..Vm::new(Vmm::Bhyve, Arch::X86_64, work.clone())
    };
    let result = (|| -> Result<Vec<(String, f64, String)>> {
        let mut session = crate::expect::Session::start(vm, log)?;
        let minute = Duration::from_secs(60);
        let started = session
            .expect("login: ", Duration::from_secs(300))
            .and_then(|()| session.send("root\n"))
            .and_then(|()| session.expect(crate::multiuser::ROOT_PROMPT, minute))
            .and_then(|()| {
                session.send(&format!(
                    "mount -o ro /dev/vtbd0 /mnt && sh /mnt/run.sh {}\n",
                    parts.join(" ")
                ))
            });
        // The parts take most of an hour on the slower side; the guest
        // powers itself off after them, or after one fails.
        let exited = session.finish(Duration::from_secs(3 * 3600))?;
        started?;
        let text = fs::read_to_string(log)?;
        parse(&text).map_err(|e| format!("{}: {e} (exited: {exited})", log.display()).into())
    })();
    let _ = fs::remove_file(&work);
    let _ = fs::remove_file(&second);
    result
}
