// SPDX-License-Identifier: BSD-2-Clause
//! `cargo xtask perf`: the performance comparison against FreeBSD
//! (docs/PERFORMANCE.md).
//!
//! Runs on the FreeBSD build server (`cargo xtask --remote perf`). Each
//! run boots one kernel in a pinned bhyve VM and collects the in-kernel
//! benchmark output (tests/perf/README.md): AbyssBSD with
//! `abyss.bench=<suite>`, and stock FreeBSD 15.1 with the `kbench` module,
//! loaded from a second disk by `/etc/rc.local`. Runs alternate between
//! the two kernels. The report applies PERFORMANCE.md's rules and is
//! written, with the raw samples and console logs, to
//! `~/abyss/ci/perf/<time>-<rev>/`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::arch::Arch;
use crate::base::{self, RELEASE};
use crate::build;
use crate::cli::Args;
use crate::image;
use crate::qemu::{Outcome, Vm, Vmm};
use crate::util::{self, Result};

mod board;
mod p11;
mod p7;

const VM_IMAGE: &str = "FreeBSD-15.1-RELEASE-amd64-ufs.raw.xz";
const VM_IMAGE_ARM64: &str = "FreeBSD-15.1-RELEASE-arm64-aarch64-ufs.raw.xz";
/// Bumped whenever [`prepare_image`] changes what it writes.
const PREP_VERSION: &str = "18";
/// The bound on a component's geometric mean of AbyssBSD's medians over
/// FreeBSD's (ADR-0014); a single benchmark over it is only reported.
const BOUND: f64 = 1.02;
/// FreeBSD-side coefficient of variation above which a benchmark cannot
/// resolve the bound.
const MAX_CV: f64 = 0.01;
const BOOTSTRAP: usize = 2000;

const USAGE: &str = "usage: cargo xtask --remote perf [--suite p2|p3|p4|p5|p6|p6.thr|p6.event|p6.unix|p6.pty|p7|p11[.build|.kbuild|.suj|.swap]|vt|snd|diag] [--runs N] [--prepare] \
                     [--freebsd-only [--prof] | --abyss-only [--prof [--prof-cpu N]]]\n       \
                     cargo xtask perf --platform opi6p|x870e --dir DIR [--rev REV]";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Side {
    FreeBsd,
    Abyss,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Self::FreeBsd => "freebsd",
            Self::Abyss => "abyss",
        }
    }
}

pub(crate) fn cmd(mut args: Args) -> Result<()> {
    // The Orange Pi 6 Plus: tests/perf/board/perf-board.sh runs the suites;
    // this makes the report from its logs.
    if let Some(platform) = args.take_value("--platform")? {
        let dir = args.take_value("--dir")?;
        let rev = args.take_value("--rev")?;
        args.finish()?;
        let (Some(p), Some(dir)) = (
            match platform.as_str() {
                "opi6p" => Some(board::OPI6P),
                "x870e" => Some(board::X870E),
                _ => None,
            },
            dir,
        ) else {
            return Err(USAGE.into());
        };
        let rev = match rev {
            Some(r) => r,
            None => util::output(Command::new("git").args(["rev-parse", "--short", "HEAD"]))?
                .trim()
                .to_owned(),
        };
        return board::report(Path::new(&dir), &rev, p);
    }
    let suite = args.take_value("--suite")?.unwrap_or_else(|| "p2".into());
    let runs: usize = args
        .take_value("--runs")?
        .map_or(Ok(10), |s| s.parse())
        .map_err(|_| "bad --runs")?;
    let prepare_only = args.take_flag("--prepare");
    // FreeBSD's numbers alone: a baseline for a suite AbyssBSD cannot run
    // yet (p4 until its system calls are in).
    let freebsd_only = args.take_flag("--freebsd-only");
    // AbyssBSD's numbers alone, for investigating; with `--prof`, under
    // the kernel's sampling profiler (`abyss.prof`), whose reports, one
    // per benchmark, are printed.
    let abyss_only = args.take_flag("--abyss-only");
    // With `--freebsd-only`: the userland suite under DTrace's profile
    // provider, each benchmark's busiest kernel functions printed as
    // `prof fbsd` lines, to set beside AbyssBSD's.
    let prof = args.take_flag("--prof");
    // With `--prof`: the functions of one CPU's samples only (ubench runs
    // bound to CPU 1).
    let prof_cpu = args.take_value("--prof-cpu")?;
    args.finish()?;
    if freebsd_only && abyss_only
        || prof && !(abyss_only || freebsd_only)
        || prof_cpu.is_some() && !(prof && abyss_only)
    {
        return Err(USAGE.into());
    }
    // `diag` holds AbyssBSD-side diagnostics, some with FreeBSD
    // counterparts; it is for investigation, not gating.
    if ![
        "p2", "p3", "p4", "p5", "p6", "p6.thr", "p6.event", "p6.unix", "p6.pty", "p7", "vt", "snd",
        "diag",
    ]
    .contains(&suite.as_str())
        && !p11::is(&suite)
    {
        return Err(format!(
            "unknown suite `{suite}` (p2, p3, p4, p5, p6, p6.thr, p6.event, p6.unix, p6.pty, p7, \
             p11, p11.build, p11.kbuild, p11.suj, p11.swap, vt, snd, diag)"
        )
        .into());
    }
    // All of p6 runs multi-user, from the installed root on both sides,
    // and times the boot as well (`run_multiuser`); `p6.thr`, `p6.event`,
    // `p6.unix`, and `p6.pty` need only the static ubench.
    let multiuser = suite == "p6";
    // p7 also runs multi-user, from the installed root with the network
    // (`p7::run_one`).
    let net = suite == "p7";
    // p11 builds on both systems, from a disk of its own (`p11`).
    let selfhost = p11::is(&suite);
    if !cfg!(target_os = "freebsd") {
        return Err(format!("perf needs bhyve: run it on the build server\n{USAGE}").into());
    }
    // A perf run must have the server to itself: share CI's lock.
    if std::env::var_os("ABYSS_PERF_LOCKED").is_none() {
        let lock = home().join("abyss/ci/.lock");
        eprintln!("xtask: perf: waiting for {}", lock.display());
        return util::run(
            Command::new("lockf")
                .arg("-k")
                .arg(lock)
                .arg(std::env::current_exe()?)
                .args(std::env::args().skip(1))
                .env("ABYSS_PERF_LOCKED", "1"),
        );
    }

    let dirs = Dirs::new();
    fs::create_dir_all(&dirs.perf)?;
    let freebsd = if selfhost {
        p11::prepare(&dirs)?
    } else if multiuser {
        prepare_multiuser_image(&dirs)?
    } else if net {
        prepare_net_image(&dirs)?
    } else {
        prepare_image(&dirs)?
    };
    let kbench = build_kbench(&dirs)?;
    let ubench = if suite.starts_with("p6") || net {
        build_ubench_p6(&dirs)?
    } else {
        build_ubench(&dirs)?
    };
    if prepare_only {
        eprintln!(
            "xtask: perf: prepared {}, {} and {}",
            freebsd.display(),
            kbench.display(),
            ubench.display()
        );
        return Ok(());
    }

    let rev = std::env::var("ABYSS_REV").unwrap_or_else(|_| "unknown".into());
    let stamp = util::output(Command::new("date").arg("+%Y%m%d-%H%M%S"))?;
    let out = home()
        .join("abyss/ci/perf")
        .join(format!("{}-{}", stamp.trim(), rev));
    fs::create_dir_all(out.join("logs"))?;

    // The userland suites run ubench; the earlier ones, kbench. The file
    // systems' suite also needs its tree and fsx beside it.
    let userland = [
        "p4", "p5", "p6", "p6.thr", "p6.event", "p6.unix", "p6.pty", "p7", "vt", "snd",
    ]
    .contains(&suite.as_str())
        || selfhost;
    let bench = if userland { &ubench } else { &kbench };
    let extras = if selfhost {
        vec![build_tree(&dirs)?]
    } else if suite == "p5" {
        vec![build_tree(&dirs)?, build_fsx(&dirs)?]
    } else if net {
        p7::iperf3(&dirs)?
    } else {
        Vec::new()
    };
    let freebsd_prof = prof && freebsd_only;
    if freebsd_prof && !userland {
        return Err("--freebsd-only --prof profiles the userland suites (p4, p5)".into());
    }
    let bench_disk = make_bench_disk(&out, bench, &suite, &extras, freebsd_prof)?;
    let opts = build::Options {
        release: true,
        ktest: false,
    };
    // The userland suite runs the same ubench on AbyssBSD, from the memory
    // disk (no UFS yet to read the bench disk).
    let extra: &[(&str, &Path)] = if suite == "p4" || suite == "vt" || suite == "snd" {
        &[("usr/bench/ubench", ubench.as_path())]
    } else {
        &[]
    };
    let profiler = match &prof_cpu {
        Some(cpu) => format!(" abyss.prof abyss.prof.cpu={cpu}"),
        None if prof => " abyss.prof".to_owned(),
        None => String::new(),
    };
    // `ABYSS_PERF_CMDLINE`: more words for AbyssBSD's command line, to
    // measure a switch (a tunable) against the same run without it.
    let profiler = match std::env::var("ABYSS_PERF_CMDLINE") {
        Ok(words) if !words.is_empty() => format!("{profiler} {words}"),
        _ => profiler,
    };
    let cmdline = format!("abyss.bench={suite}{profiler}");
    // The multi-user suites boot the installed root, the profiler's
    // reports going to the serial console with the results.
    let multiuser_cmdline = format!("{MULTIUSER_CMDLINE}{profiler}");
    let abyss = if selfhost {
        p11::abyss_image(&freebsd, &out, opts, &multiuser_cmdline)?
    } else if multiuser {
        image::build_installed_root(Arch::X86_64, opts, &multiuser_cmdline)?
    } else if net {
        image::build_net_root(Arch::X86_64, opts, &multiuser_cmdline)?
    } else {
        image::build_with(Arch::X86_64, opts, &cmdline, extra)?
    };

    // p7's far ends, on the server, for every run.
    let _peers = if net {
        Some(p7::Peers::start(&ubench, &extras)?)
    } else {
        None
    };
    let mut samples: BTreeMap<String, BTreeMap<Side, Vec<f64>>> = BTreeMap::new();
    let mut raw = String::from("side\trun\tname\tvalue\tunit\n");
    let mut units = BTreeMap::new();
    for run in 0..runs {
        // Alternate which kernel goes first, so drift hits both equally.
        let order = if run % 2 == 0 {
            [Side::FreeBsd, Side::Abyss]
        } else {
            [Side::Abyss, Side::FreeBsd]
        };
        for side in order {
            if freebsd_only && side == Side::Abyss || abyss_only && side == Side::FreeBsd {
                continue;
            }
            let disk = match side {
                Side::FreeBsd => &freebsd,
                Side::Abyss => &abyss,
            };
            let log = out
                .join("logs")
                .join(format!("{}-{run:02}.log", side.name()));
            eprintln!("xtask: perf: run {}/{runs}: {}", run + 1, side.name());
            // One retry: a VM run can fail for reasons outside the kernels
            // (a console glitch, a host hiccup); the first log is kept.
            let run_one = if selfhost {
                p11::run_one
            } else if multiuser {
                run_multiuser
            } else if net {
                p7::run_one
            } else {
                run_one
            };
            let results = match run_one(disk, &bench_disk, &log) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("xtask: perf: {e}; retrying once");
                    run_one(disk, &bench_disk, &log.with_extension("retry.log"))?
                }
            };
            if prof {
                let text = fs::read_to_string(&log)?;
                for line in text.lines().filter(|l| l.starts_with("prof ")) {
                    println!("{line}");
                }
            }
            for (name, value, unit) in results {
                let _ = writeln!(raw, "{}\t{run}\t{name}\t{value}\t{unit}", side.name());
                units.insert(name.clone(), unit);
                samples
                    .entry(name)
                    .or_default()
                    .entry(side)
                    .or_default()
                    .push(value);
            }
        }
    }
    fs::write(out.join("samples.tsv"), raw)?;
    fs::write(out.join("environment.txt"), environment(&rev))?;
    if selfhost {
        // Gigabytes each, and made again by the next run.
        fs::remove_file(&abyss)?;
    }

    if abyss_only {
        for (name, sides) in &samples {
            let v = &sides[&Side::Abyss];
            println!("{name:<24} {:>14.1} {}", median(v), units[name]);
        }
        eprintln!("xtask: perf: results in {}", out.display());
        return Ok(());
    }
    let report = Report::new(&samples, &units);
    let text = if freebsd_only {
        report.render_baseline(&suite, runs)
    } else {
        report.render(&suite, &rev, runs)
    };
    fs::write(out.join("report.txt"), &text)?;
    print!("{text}");
    eprintln!("xtask: perf: results in {}", out.display());
    if freebsd_only {
        return Ok(());
    }
    if report.failures() > 0 {
        return Err(format!("{} component(s) over the bound", report.failures()).into());
    }
    Ok(())
}

pub(crate) fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

/// Where perf keeps its inputs.
struct Dirs {
    perf: PathBuf,
    dist: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let perf = home().join("abyss/perf");
        Self {
            dist: perf.join("dist"),
            perf,
        }
    }
}

/// `doas <cmd> <args>`, failing on a non-zero exit.
pub(crate) fn doas(args: &[&str]) -> Result<String> {
    util::output(Command::new("doas").args(args))
}

/// Checks `file` against the SHA-256 recorded for `name` in `sums`, a
/// `CHECKSUM.SHA256` file (`SHA256 (name) = hex`) or a release `MANIFEST`
/// (`name<TAB>hex<TAB>…`).
fn verify(file: &Path, name: &str, sums: &Path) -> Result<()> {
    let text = fs::read_to_string(sums).map_err(|e| format!("{}: {e}", sums.display()))?;
    let want = text
        .lines()
        .find_map(|l| {
            l.strip_prefix(&format!("SHA256 ({name}) = "))
                .or_else(|| {
                    let mut f = l.split('\t');
                    (f.next() == Some(name)).then(|| f.next()).flatten()
                })
                .map(str::trim)
        })
        .ok_or_else(|| format!("{name} not listed in {}", sums.display()))?;
    let got = util::output(Command::new("sha256").arg("-q").arg(file))?;
    if got.trim() != want {
        return Err(format!("{}: SHA-256 mismatch", file.display()).into());
    }
    Ok(())
}

/// The prepared FreeBSD VM image booting single-user, and a directory for
/// work beside it. In single-user mode init gives the shell the console as
/// its controlling terminal, as AbyssBSD's boot-to-shell does.
pub(crate) fn freebsd_single_user_image() -> Result<(PathBuf, PathBuf)> {
    let dirs = Dirs::new();
    fs::create_dir_all(&dirs.perf)?;
    let base = prepare_image(&dirs)?;
    let img = dirs.perf.join(format!("freebsd-{RELEASE}-single.img"));
    let stamp = img.with_extension("img.prepared");
    if img.exists() && fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == PREP_VERSION) {
        return Ok((img, dirs.perf));
    }
    let tmp = img.with_extension("img.tmp");
    fs::copy(&base, &tmp)?;
    with_root(&dirs, &tmp, |mnt| {
        let conf = mnt.join("boot/loader.conf.local");
        let text = fs::read_to_string(&conf)? + "boot_single=\"YES\"\n";
        let staging = mnt.with_file_name("staging");
        fs::create_dir_all(&staging)?;
        let src = staging.join("loader.conf.local");
        fs::write(&src, text)?;
        doas(&[
            "install",
            "-o",
            "root",
            "-g",
            "wheel",
            "-m",
            "644",
            &src.to_string_lossy(),
            &conf.to_string_lossy(),
        ])?;
        Ok(())
    })?;
    fs::rename(&tmp, &img)?;
    fs::write(&stamp, PREP_VERSION)?;
    Ok((img, dirs.perf))
}

/// Bumped whenever [`freebsd_multiuser_image`] changes what it writes.
const MULTIUSER_PREP_VERSION: &str = "1";

/// FreeBSD 15.1's release VM image for `arch`, configured as its installer
/// would leave it (docs/MULTIUSER.md §14, [`crate::multiuser`]): the
/// installer's `rc.conf` and time zone, both consoles (`boot_multicons`,
/// the serial one primary, so `getty` runs on `ttyu0` and `ttyv0`), and
/// no first-boot scripts. Returns the image and the directory to work in.
pub(crate) fn freebsd_multiuser_image(arch: Arch) -> Result<(PathBuf, PathBuf)> {
    freebsd_installed_image(
        arch,
        "multiuser",
        MULTIUSER_PREP_VERSION,
        crate::multiuser::installed_files,
    )
}

/// Bumped whenever [`freebsd_net_image`] changes what it writes.
const NET_PREP_VERSION: &str = "1";

/// As [`freebsd_multiuser_image`], with the installer's lines for a DHCP
/// and SLAAC `vtnet0` and `sshd` ([`crate::net`]).
pub(crate) fn freebsd_net_image(arch: Arch) -> Result<(PathBuf, PathBuf)> {
    freebsd_installed_image(arch, "net", NET_PREP_VERSION, crate::net::installed_files)
}

/// FreeBSD's release image for `arch` with `files` (from the base tree)
/// installed over it, both consoles, and no first-boot scripts, kept as
/// `freebsd-<release>-<arch>-<kind>.img` until `version` changes.
fn freebsd_installed_image(
    arch: Arch,
    kind: &str,
    version: &str,
    files: fn(&Path) -> Result<crate::multiuser::InstalledFiles>,
) -> Result<(PathBuf, PathBuf)> {
    let dirs = Dirs::new();
    fs::create_dir_all(&dirs.perf)?;
    let (xz, sums) = match arch {
        Arch::X86_64 => (dirs.dist.join(VM_IMAGE), dirs.dist.join("CHECKSUM.SHA256")),
        Arch::Aarch64 => (
            dirs.dist.join("arm64").join(VM_IMAGE_ARM64),
            dirs.dist.join("arm64/CHECKSUM.SHA256"),
        ),
    };
    let img = dirs
        .perf
        .join(format!("freebsd-{RELEASE}-{arch}-{kind}.img"));
    let stamp = img.with_extension("img.prepared");
    if img.exists() && fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == version) {
        return Ok((img, dirs.perf));
    }
    let name = xz.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    eprintln!("xtask: preparing {} from {}", img.display(), xz.display());
    verify(&xz, name, &sums)?;
    let tmp = img.with_extension("img.tmp");
    let status = Command::new("xz")
        .arg("-dc")
        .arg(&xz)
        .stdout(fs::File::create(&tmp)?)
        .status()?;
    if !status.success() {
        return Err("xz failed".into());
    }
    with_root(&dirs, &tmp, |mnt| {
        let loader = "autoboot_delay=\"0\"\nbeastie_disable=\"YES\"\n\
                      boot_multicons=\"YES\"\nboot_serial=\"YES\"\n\
                      console=\"comconsole,efi\"\n";
        let mut files = files(mnt)?;
        files.push(("boot/loader.conf.local", 0o644, loader.as_bytes().to_vec()));
        install_files(mnt, &files)?;
        doas(&["rm", "-f", &mnt.join("firstboot").to_string_lossy()])?;
        Ok(())
    })?;
    fs::rename(&tmp, &img)?;
    fs::write(&stamp, version)?;
    Ok((img, dirs.perf))
}

/// Installs `files` (path under the root, mode, contents) into the root
/// mounted at `mnt`, owned by root.
pub(crate) fn install_files(mnt: &Path, files: &[(&str, u32, Vec<u8>)]) -> Result<()> {
    let staging = mnt.with_file_name("staging");
    fs::create_dir_all(&staging)?;
    for (path, mode, data) in files {
        let src = staging.join(path.replace('/', "_"));
        fs::write(&src, data)?;
        let dst = mnt.join(path);
        doas(&[
            "install",
            "-o",
            "root",
            "-g",
            "wheel",
            "-m",
            &format!("{mode:o}"),
            &src.to_string_lossy(),
            &dst.to_string_lossy(),
        ])?;
    }
    Ok(())
}

/// Runs `f` on the root file system of raw disk image `img`, mounted.
fn with_root(dirs: &Dirs, img: &Path, f: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    mounted_root(img, &dirs.perf.join("mnt"), f)
}

/// Runs `f` on the root file system of raw disk image `img`, mounted on
/// `mnt` (created if need be).
pub(crate) fn mounted_root(
    img: &Path,
    mnt: &Path,
    f: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let md = doas(&[
        "mdconfig",
        "-a",
        "-t",
        "vnode",
        "-f",
        &img.to_string_lossy(),
    ])?;
    let md = md.trim().to_owned();
    fs::create_dir_all(mnt)?;
    let result = (|| -> Result<()> {
        let part = rootfs_partition(&md)?;
        doas(&["mount", &format!("/dev/{part}"), &mnt.to_string_lossy()])?;
        let r = f(mnt);
        doas(&["umount", &mnt.to_string_lossy()])?;
        r
    })();
    let _ = doas(&["mdconfig", "-d", "-u", &md]);
    result
}

/// The FreeBSD VM image, configured to run the benchmark at boot and power
/// off: serial console, no daemons that need not run, and an `rc.local`
/// that loads `kbench.ko` from the second disk.
fn prepare_image(dirs: &Dirs) -> Result<PathBuf> {
    let img = dirs.perf.join(format!("freebsd-{RELEASE}-kbench.img"));
    let stamp = img.with_extension("img.prepared");
    if img.exists() && fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == PREP_VERSION) {
        return Ok(img);
    }
    let xz = dirs.dist.join(VM_IMAGE);
    eprintln!(
        "xtask: perf: preparing {} from {}",
        img.display(),
        xz.display()
    );
    verify(&xz, VM_IMAGE, &dirs.dist.join("CHECKSUM.SHA256"))?;
    let tmp = img.with_extension("img.tmp");
    let out = fs::File::create(&tmp)?;
    let status = Command::new("xz")
        .arg("-dc")
        .arg(&xz)
        .stdout(out)
        .status()?;
    if !status.success() {
        return Err("xz failed".into());
    }

    with_root(dirs, &tmp, configure_guest)?;
    fs::rename(&tmp, &img)?;
    fs::write(&stamp, PREP_VERSION)?;
    Ok(img)
}

/// The boot options of AbyssBSD's installed root, as the multi-user boot
/// cases give them: both consoles, the serial one primary.
const MULTIUSER_CMDLINE: &str = "boot_multicons=YES boot_serial=YES";

/// Bumped whenever [`prepare_multiuser_image`] changes what it writes.
const MULTIUSER_PERF_VERSION: &str = "1";

/// FreeBSD's side of suite `p6`: the release image as its installer leaves
/// it ([`freebsd_multiuser_image`]), as AbyssBSD's installed root is, with
/// PTI off as for every suite ([`configure_guest`]).
fn prepare_multiuser_image(dirs: &Dirs) -> Result<PathBuf> {
    let (base, _) = freebsd_multiuser_image(Arch::X86_64)?;
    without_pti(dirs, &base, "p6", MULTIUSER_PERF_VERSION)
}

/// Bumped whenever [`prepare_net_image`] changes what it writes.
const NET_PERF_VERSION: &str = "1";

/// FreeBSD's side of suite `p7`: as [`prepare_multiuser_image`], from the
/// image with the network configured ([`freebsd_net_image`]).
fn prepare_net_image(dirs: &Dirs) -> Result<PathBuf> {
    let (base, _) = freebsd_net_image(Arch::X86_64)?;
    without_pti(dirs, &base, "p7", NET_PERF_VERSION)
}

/// A copy of `base` with PTI off, kept as `freebsd-<release>-<suite>.img`
/// until `version` changes.
fn without_pti(dirs: &Dirs, base: &Path, suite: &str, version: &str) -> Result<PathBuf> {
    let img = dirs.perf.join(format!("freebsd-{RELEASE}-{suite}.img"));
    let stamp = img.with_extension("img.prepared");
    if img.exists() && fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == version) {
        return Ok(img);
    }
    let tmp = img.with_extension("img.tmp");
    util::run(Command::new("cp").arg(base).arg(&tmp))?;
    with_root(dirs, &tmp, |mnt| {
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

/// The image's UFS partition on memory disk `md`.
fn rootfs_partition(md: &str) -> Result<String> {
    let table = util::output(Command::new("gpart").args(["show", "-p", md]))?;
    table
        .lines()
        .find(|l| l.contains("freebsd-ufs"))
        .and_then(|l| l.split_whitespace().nth(2))
        .map(str::to_owned)
        .ok_or_else(|| format!("no freebsd-ufs partition on {md}").into())
}

/// Writes the guest configuration into the mounted root at `mnt`.
///
/// PTI is off, as stock FreeBSD sets it on this hardware: it decides from
/// `IA32_ARCH_CAPABILITIES.RDCL_NO`, which bhyve does not pass through, so
/// a guest on a CPU immune to Meltdown would otherwise isolate its page
/// tables anyway and pay for it on every kernel entry (`getpid` 240 ns
/// against 67 ns on the host). `rc.local` prints the mitigations in force.
fn configure_guest(mnt: &Path) -> Result<()> {
    let files: [(&str, &str, &str); 3] = [
        (
            "boot/loader.conf.local",
            "644",
            "autoboot_delay=\"0\"\nbeastie_disable=\"YES\"\nconsole=\"comconsole\"\n\
             vm.pmap.pti=\"0\"\n",
        ),
        (
            "etc/rc.conf.local",
            "644",
            "growfs_enable=\"NO\"\nsendmail_enable=\"NONE\"\nsshd_enable=\"NO\"\n\
             ntpd_enable=\"NO\"\ncron_enable=\"NO\"\nsyslogd_enable=\"NO\"\n\
             dumpdev=\"NO\"\nupdate_motd=\"NO\"\n",
        ),
        (
            "etc/rc.local",
            "755",
            "#!/bin/sh\n# AbyssBSD cargo xtask perf / freebsd-record: run the second disk's\n\
             # script, or the kbench suite it names; then power off.\n\
             # kbench runs with vtbd1 unmounted: it reads and detaches it.\n\
             # The virtio devices' interrupts go to CPU 0, where AbyssBSD puts\n\
             # them. NVMe's stay where FreeBSD binds them, a queue's on its\n\
             # CPU: AbyssBSD binds them so too.\n\
             sysctl vm.pmap.pti hw.ibrs_active hw.mds_disable_state\n\
             if mount -o ro /dev/vtbd1 /mnt; then\n\
             \tif [ -f /mnt/run.sh ]; then\n\
             \t\tsh /mnt/run.sh\n\
             \t\tumount /mnt\n\
             \telse\n\
             \t\trm -f /tmp/kbench.ko /tmp/ubench /tmp/tree.tar /tmp/fsx\n\
             \t\tcp /mnt/kbench.ko /mnt/ubench /mnt/suite /mnt/tree.tar /mnt/fsx /tmp/ 2>/dev/null\n\
             \t\tumount /mnt\n\
             \t\tfor irq in $(vmstat -ai | awk '/virtio_pci/ { sub(/^irq/, \"\", $1); sub(/:$/, \"\", $1); print $1 }'); do\n\
             \t\t\tcpuset -l 0 -x \"$irq\"\n\
             \t\tdone\n\
             \t\tvmstat -ai | grep -E 'virtio_pci|nvme'\n\
             \t\tif [ -f /tmp/ubench ]; then\n\
             \t\t\t/tmp/ubench \"$(cat /tmp/suite)\"\n\
             \t\telse\n\
             \t\t\tkldload /tmp/kbench.ko && sysctl debug.kbench.run=\"$(cat /tmp/suite)\" >/dev/null\n\
             \t\tfi\n\
             \tfi\n\
             fi\npoweroff\n",
        ),
    ];
    let staging = mnt.with_file_name("staging");
    fs::create_dir_all(&staging)?;
    for (path, mode, text) in files {
        let src = staging.join(path.replace('/', "_"));
        fs::write(&src, text)?;
        let dst = mnt.join(path);
        doas(&[
            "install",
            "-o",
            "root",
            "-g",
            "wheel",
            "-m",
            mode,
            &src.to_string_lossy(),
            &dst.to_string_lossy(),
        ])?;
    }
    // First-boot scripts would make the first run unlike the others.
    doas(&["rm", "-f", &mnt.join("firstboot").to_string_lossy()])?;
    Ok(())
}

/// Builds `kbench.ko` against the release's kernel sources.
fn build_kbench(dirs: &Dirs) -> Result<PathBuf> {
    let src = dirs.perf.join("src");
    let sys = src.join("usr/src/sys");
    if !sys.join("kern").is_dir() {
        let txz = dirs.dist.join("src.txz");
        verify(&txz, "src.txz", &dirs.dist.join("MANIFEST"))?;
        fs::create_dir_all(&src)?;
        eprintln!("xtask: perf: extracting kernel sources");
        util::run(
            Command::new("tar")
                .arg("-xf")
                .arg(&txz)
                .arg("-C")
                .arg(&src)
                .arg("usr/src/sys"),
        )?;
    }
    let obj = dirs.perf.join("kbench-obj");
    fs::create_dir_all(&obj)?;
    util::run(
        Command::new("make")
            .arg("-C")
            .arg(util::root().join("tests/perf/kbench"))
            .arg(format!("SYSDIR={}", sys.display()))
            .arg(format!("MAKEOBJDIR={}", obj.display())),
    )?;
    Ok(obj.join("kbench.ko"))
}

/// Extracts one file or directory of the release's `src.txz` into the
/// perf directory's `src/`, once.
fn release_source(dirs: &Dirs, path: &str) -> Result<PathBuf> {
    let src = dirs.perf.join("src");
    let at = src.join(path);
    if !at.exists() {
        let txz = dirs.dist.join("src.txz");
        verify(&txz, "src.txz", &dirs.dist.join("MANIFEST"))?;
        fs::create_dir_all(&src)?;
        eprintln!("xtask: perf: extracting {path}");
        util::run(
            Command::new("tar")
                .arg("-xf")
                .arg(&txz)
                .arg("-C")
                .arg(&src)
                .arg(path),
        )?;
    }
    Ok(at)
}

/// Builds FreeBSD's `fsx` (from the release's sources: it is under the
/// APSL, and never copied into this repository) as a static binary.
fn build_fsx(dirs: &Dirs) -> Result<PathBuf> {
    let source = release_source(dirs, "usr/src/tools/regression/fsx")?.join("fsx.c");
    let out = dirs.perf.join("fsx");
    base::cc_static_foreign(Arch::X86_64, &source, &out)?;
    Ok(out)
}

/// The tree `fs.*.extract` unpacks and `fs.*.find` walks: `base.txz`'s
/// `/usr/share` and `/usr/include` (about 25,600 files, 124 MiB) as an
/// uncompressed tar, so the benchmark measures the file system, not xz.
fn build_tree(dirs: &Dirs) -> Result<PathBuf> {
    let out = dirs.perf.join("tree.tar");
    if out.exists() {
        return Ok(out);
    }
    let txz = base::dir(Arch::X86_64).join("base.txz");
    let work = dirs.perf.join("tree");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work)?;
    eprintln!("xtask: perf: building {}", out.display());
    util::run(
        Command::new("tar")
            .arg("-xf")
            .arg(&txz)
            .arg("-C")
            .arg(&work)
            .args(["./usr/share", "./usr/include"]),
    )?;
    let tmp = out.with_extension("tar.tmp");
    util::run(
        Command::new("tar")
            .arg("-cf")
            .arg(&tmp)
            .arg("-C")
            .arg(&work)
            .arg("usr"),
    )?;
    fs::rename(&tmp, &out)?;
    let _ = fs::remove_dir_all(&work);
    Ok(out)
}

/// Builds `ubench`, the userland suites' static binary, for the bhyve guests.
fn build_ubench(dirs: &Dirs) -> Result<PathBuf> {
    let out = dirs.perf.join("ubench");
    base::cc_static(
        Arch::X86_64,
        &util::root().join("tests/perf/ubench/ubench.c"),
        &out,
    )?;
    Ok(out)
}

/// `ubench` with suite `p6`, which needs threads: built apart, with
/// libthr (`-lthr`: the trimmed sysroot has no `libpthread.a` link), so
/// the earlier suites' binary stays as it was. Same name, so
/// the guests' scripts run it unchanged.
fn build_ubench_p6(dirs: &Dirs) -> Result<PathBuf> {
    let dir = dirs.perf.join("ubench-p6");
    fs::create_dir_all(&dir)?;
    let out = dir.join("ubench");
    base::cc_static_with(
        Arch::X86_64,
        &util::root().join("tests/perf/ubench/ubench.c"),
        &["-DUB_P6", "-lthr"],
        &out,
    )?;
    Ok(out)
}

/// `cargo xtask ubench [--arch A] [--runs N]`: the P4 suite on AbyssBSD
/// alone, in local QEMU (KVM where it can), for comparing AbyssBSD with
/// itself while working on it. The numbers that count come from `perf`,
/// against FreeBSD on the same bhyve host.
/// `cargo xtask --remote net-soak [--duration SECONDS]`: `iperf3` over the
/// test bridge, an hour unless told otherwise, and what the kernel held
/// before and after (docs/NETWORKING.md §16). A milestone's check, not a
/// boot case: it has the server to itself, as a perf run does.
pub(crate) fn cmd_soak(mut args: Args) -> Result<()> {
    let secs: u64 = match args.take_value("--duration")? {
        Some(s) => s.parse().map_err(|_| format!("bad --duration `{s}`"))?,
        None => 3600,
    };
    // Stock FreeBSD on the same bridge: what a rate here should look like.
    let freebsd = args.take_flag("--freebsd");
    // A short script of its own instead (`tests/net/probes/`), for
    // investigating, and under the kernel's profiler with `--prof`.
    let probe = args.take_value("--probe")?;
    let prof = args.take_flag("--prof");
    // With `--prof`: only CPU N's samples by function (`abyss.prof.cpu`).
    let prof_cpu = args.take_value("--prof-cpu")?;
    // With `--prof`: only the samples of the thread named so
    // (`abyss.prof.thread`).
    let prof_thread = args.take_value("--prof-thread")?;
    args.finish()?;
    if (prof_cpu.is_some() || prof_thread.is_some()) && !prof {
        return Err("net-soak: --prof-cpu and --prof-thread go with --prof".into());
    }
    if prof && (freebsd || probe.is_none()) {
        return Err("net-soak: --prof goes with --probe, on AbyssBSD".into());
    }
    let probe_script = probe.as_deref().map(fs::read_to_string).transpose()?;
    if !cfg!(target_os = "freebsd") {
        return Err("net-soak needs bhyve: run it on the build server".into());
    }
    if std::env::var_os("ABYSS_PERF_LOCKED").is_none() {
        let lock = home().join("abyss/ci/.lock");
        eprintln!("xtask: net-soak: waiting for {}", lock.display());
        return util::run(
            Command::new("lockf")
                .arg("-k")
                .arg(lock)
                .arg(std::env::current_exe()?)
                .args(std::env::args().skip(1))
                .env("ABYSS_PERF_LOCKED", "1"),
        );
    }
    let dirs = Dirs::new();
    fs::create_dir_all(&dirs.perf)?;
    let ubench = build_ubench_p6(&dirs)?;
    let extras = p7::iperf3(&dirs)?;
    let stamp = util::output(Command::new("date").arg("+%Y%m%d-%H%M%S"))?;
    let out = home().join("abyss/ci/soak").join(stamp.trim());
    fs::create_dir_all(&out)?;
    let bench_disk = make_bench_disk(&out, &ubench, "p7.soak", &extras, false)?;
    if let Some(script) = &probe_script {
        // The soak's script replaced, and the disk made again with it.
        fs::write(out.join("bench-disk").join("run.sh"), script)?;
        remake_bench_disk(&out)?;
    }
    let opts = build::Options {
        release: true,
        ktest: false,
    };
    let disk = if freebsd {
        prepare_net_image(&dirs)?
    } else {
        let mut cmdline = MULTIUSER_CMDLINE.to_owned();
        if prof {
            cmdline.push_str(" abyss.prof");
        }
        if let Some(cpu) = &prof_cpu {
            cmdline.push_str(&format!(" abyss.prof.cpu={cpu}"));
        }
        if let Some(t) = &prof_thread {
            cmdline.push_str(&format!(" abyss.prof.thread={t}"));
        }
        image::build_net_root(Arch::X86_64, opts, &cmdline)?
    };
    let _peers = p7::Peers::start(&ubench, &extras)?;
    let log = out.join("console.log");
    if probe.is_some() {
        eprintln!("xtask: net-soak: probe, console in {}", log.display());
        print!("{}", p7::probe(&disk, &bench_disk, &log, secs)?);
        return Ok(());
    }
    eprintln!("xtask: net-soak: {secs} s, console in {}", log.display());
    let seen = p7::soak(&disk, &bench_disk, &log, secs)?;
    println!("net-soak: {seen}");
    println!("net-soak: PASS");
    Ok(())
}

pub(crate) fn cmd_ubench(mut args: Args) -> Result<()> {
    let arches = Arch::from_args(&mut args)?;
    let runs: usize = args
        .take_value("--runs")?
        .map_or(Ok(1), |s| s.parse())
        .map_err(|_| "bad --runs")?;
    let bhyve = args.take_flag("--bhyve");
    args.finish()?;
    if bhyve && !cfg!(target_os = "freebsd") {
        return Err("ubench --bhyve needs bhyve: run it on the build server".into());
    }
    for arch in arches {
        let vmm = if bhyve { Vmm::Bhyve } else { Vmm::Qemu };
        if crate::qemu::skip_test("ubench", vmm, arch) {
            continue;
        }
        let dir = util::root().join("build").join(arch.to_string());
        fs::create_dir_all(&dir)?;
        let bin = dir.join("ubench");
        base::cc_static(arch, &util::root().join("tests/perf/ubench/ubench.c"), &bin)?;
        let opts = build::Options {
            release: true,
            ktest: false,
        };
        let disk = image::build_with(
            arch,
            opts,
            "abyss.bench=p4 abyss.qemu_exit=1",
            &[("usr/bench/ubench", bin.as_path())],
        )?;
        let mut all: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        let mut units = BTreeMap::new();
        for run in 0..runs {
            let log = dir.join(format!("ubench-{run}.log"));
            let vm = if bhyve {
                // As `perf` runs AbyssBSD, without its disks.
                Vm {
                    smp: 8,
                    mem: "2G".into(),
                    pin: true,
                    ..Vm::new(Vmm::Bhyve, arch, disk.clone())
                }
            } else {
                Vm {
                    smp: 8,
                    mem: "2G".into(),
                    test_devices: true,
                    ..Vm::new(Vmm::Qemu, arch, disk.clone())
                }
            };
            vm.run_until(Duration::from_secs(900), &log, false, &|line: &str| {
                (line.contains("panic:") || line.contains("fatal trap"))
                    .then(|| Outcome::Failed(line.to_owned()))
            })?;
            let text = fs::read_to_string(&log)?;
            for (name, value, unit) in
                parse(&text).map_err(|e| format!("{}: {e}", log.display()))?
            {
                units.insert(name.clone(), unit);
                all.entry(name).or_default().push(value);
            }
        }
        let vmm = if bhyve { "bhyve" } else { "local QEMU" };
        println!("ubench p4 on AbyssBSD ({arch}, {vmm}), median of {runs}");
        for (name, mut v) in all {
            v.sort_by(f64::total_cmp);
            let unit = units.get(&name).map_or("", String::as_str);
            println!("{name:<24} {:>12.1} {unit}", v[v.len() / 2]);
        }
    }
    Ok(())
}

/// The second disk: a UFS file system holding the benchmark (`kbench.ko`,
/// or the `ubench` binary), the suite name, and the suite's `extras`.
/// Attached to both kernels' VMs, so the configurations match.
fn make_bench_disk(
    out: &Path,
    bench: &Path,
    suite: &str,
    extras: &[PathBuf],
    freebsd_prof: bool,
) -> Result<PathBuf> {
    let dir = out.join("bench-disk");
    fs::create_dir_all(&dir)?;
    for file in core::iter::once(bench).chain(extras.iter().map(PathBuf::as_path)) {
        let name = file.file_name().ok_or("bench file has no name")?;
        fs::copy(file, dir.join(name))?;
    }
    fs::write(dir.join("suite"), suite)?;
    if suite == "p6" {
        fs::write(dir.join("run.sh"), MULTIUSER_RUN)?;
    }
    if suite == "p7" {
        fs::write(dir.join("run.sh"), p7::script())?;
    }
    if suite == "p7.soak" {
        fs::write(dir.join("run.sh"), p7::soak_script())?;
    }
    if p11::is(suite) {
        p11::bench_files(&dir)?;
    }
    if freebsd_prof {
        // FreeBSD's rc.local runs `run.sh` in place of the suite.
        fs::write(dir.join("run.sh"), FREEBSD_PROF_RUN)?;
        fs::write(dir.join("prof.d"), FREEBSD_PROF_D)?;
    }
    // The NVMe disk: the P3 suite reads it (zeros are fine), the P5 suite
    // formats it. Sparse.
    let nvme = if suite == "p5" { 4 << 30 } else { 64 << 20 };
    fs::File::create(out.join("nvme.img"))?.set_len(nvme)?;
    remake_bench_disk(out)
}

/// `out`'s bench disk, made from its `bench-disk` directory.
fn remake_bench_disk(out: &Path) -> Result<PathBuf> {
    let dir = out.join("bench-disk");
    let disk = out.join("bench-disk.img");
    let _ = fs::remove_file(&disk);
    // Sized to fit, with room for makefs's own overhead. UFS2 (makefs
    // makes UFS1 by default), which AbyssBSD's suites mount too.
    util::run(
        Command::new("makefs")
            .args([
                "-t",
                "ffs",
                "-o",
                "version=2",
                "-M",
                "16m",
                "-f",
                "64",
                "-b",
                "10%",
            ])
            .arg(&disk)
            .arg(&dir),
    )?;
    Ok(disk)
}

/// `perf --freebsd-only --prof`'s script on the FreeBSD guest: the suite
/// as usual (the virtio devices' interrupts on CPU 0), with DTrace watching it (started apart:
/// `dtrace -c` fails to take control of it).
const FREEBSD_PROF_RUN: &str = "#!/bin/sh\n\
    cp /mnt/ubench /mnt/suite /mnt/tree.tar /mnt/fsx /mnt/prof.d /tmp/ 2>/dev/null\n\
    for irq in $(vmstat -ai | awk '/virtio_pci/ { sub(/^irq/, \"\", $1); sub(/:$/, \"\", $1); print $1 }'); do\n\
    \tcpuset -l 0 -x \"$irq\"\n\
    done\n\
    kldload dtraceall\n\
    dtrace -q -x bufsize=16m -x aggsize=16m -s /tmp/prof.d &\n\
    sleep 5\n\
    UB_PROF=1 /tmp/ubench \"$(cat /tmp/suite)\"\n\
    sleep 2\n\
    kill -INT $!\n\
    wait\n";

/// The D script: kernel PCs sampled on CPU 1 (where ubench binds itself)
/// while the benchmark samples (its `kprof pause` and `kprof resume`
/// lines, as for `abyss.prof`); at each result line, the busiest
/// functions since the last, printed and cleared.
const FREEBSD_PROF_D: &str = "\
BEGIN { on = 1; }
profile-4999 /on && cpu == 1/ { @total = count(); }
profile-4999 /on && cpu == 1 && arg0 != 0/ { @fn[func(arg0)] = count(); }
syscall::write:entry /execname == \"ubench\"/ { self->s = copyinstr(arg1, arg2 < 120 ? arg2 : 120); }
syscall::write:entry /execname == \"ubench\" && strstr(self->s, \"kprof pause\") != NULL/ { on = 0; }
syscall::write:entry /execname == \"ubench\" && strstr(self->s, \"kprof resume\") != NULL/ { on = 1; }
syscall::write:entry /execname == \"ubench\" && strstr(self->s, \"kbench \") != NULL/ {
\tprintf(\"prof fbsd %s\", self->s);
\tprinta(\"prof fbsd %@d samples on CPU 1\\n\", @total);
\ttrunc(@fn, 40);
\tprinta(\"prof fbsd %@8d %a\\n\", @fn);
\ttrunc(@fn);
\tclear(@total);
\ton = 1;
}
";

/// The commands `freebsd-record` captures, with the file each lands in.
const RECORDINGS: &[(&str, &str)] = &[
    ("devinfo -rv", "devinfo-rv.txt"),
    ("pciconf -lv", "pciconf-lv.txt"),
    ("sysctl dev", "sysctl-dev.txt"),
    ("devinfo -u", "devinfo-u.txt"),
];

/// The commands `freebsd-record --usb` captures: how FreeBSD names and
/// describes the USB and input devices (ROADMAP U.0).
const USB_RECORDINGS: &[(&str, &str)] = &[
    ("dmesg", "dmesg.txt"),
    ("devinfo -rv", "devinfo-rv.txt"),
    ("usbconfig", "usbconfig.txt"),
    ("usbconfig dump_device_desc", "usbconfig-device-desc.txt"),
    (
        "usbconfig dump_curr_config_desc",
        "usbconfig-config-desc.txt",
    ),
    (
        "ls -l /dev | grep -E ' (ukbd|hkbd|kbd|kbdmux|atkbd|da|ugen|usbctl|uhid|ums|hms|sysmouse|psm|pass|uinput)[0-9.]*( |$)'",
        "dev.txt",
    ),
    ("ls -lR /dev/input /dev/usb", "dev-input-usb.txt"),
    (
        "sysctl kern.evdev hw.usb | grep -v '\\.debug'",
        "sysctl.txt",
    ),
    ("kbdcontrol -i < /dev/ttyv0", "kbdcontrol-i.txt"),
    // `ugen`'s requests, through usbconfig (the QEMU set's Bulk-Only disk
    // is ugen0.2 and its keyboard ugen0.4): each command, then what it
    // printed and its status.
    (
        "for c in 'usbconfig -d ugen0.1 dump_string 0' 'usbconfig -d ugen0.1 dump_string 1' \
         'usbconfig -d ugen0.2 dump_string 0' 'usbconfig -d ugen0.2 dump_string 2' \
         'usbconfig -d ugen0.2 dump_string 9' 'usbconfig get_template' \
         'usbconfig -d ugen0.2 show_ifdrv' 'usbconfig -d ugen0.4 show_ifdrv' \
         'usbconfig -d ugen0.1 show_ifdrv' 'usbconfig -d ugen0.2 dump_info' \
         'usbconfig -d ugen0.2 power_on' 'usbconfig -d ugen0.2 power_save' 'usbconfig -d ugen0.2' \
         'usbconfig -d ugen0.2 power_on' 'usbconfig -d ugen0.2' \
         'usbconfig -d ugen0.2 do_request 0x80 0 0 0 2' \
         'usbconfig -d ugen0.1 do_request 0x80 0 0 0 2' \
         'usbconfig -d ugen0.2 do_request 0x80 6 0x100 0 18' \
         'usbconfig -d ugen0.2 do_request 0x80 6 0x300 0 4' \
         'usbconfig -d ugen0.1 do_request 0x80 6 0x200 0 255' \
         'usbconfig -d ugen0.1 dump_curr_config_desc' 'usbconfig -d ugen0.2 dump_all_config_desc' \
         'usbconfig -d ugen0.2 dump_stats' 'usbconfig -d ugen0.9 dump_info' 'usbconfig -u 0 -a 2' \
         'usbconfig -d ugen0.4 power_off' 'usbconfig -d ugen0.4' 'usbconfig -d ugen0.4 power_on' \
         'sleep 3' 'usbconfig -d ugen0.4' 'usbconfig -d ugen0.2 reset' 'sleep 3' \
         'usbconfig -d ugen0.2 show_ifdrv' 'usbconfig -d ugen0.2 set_config 255' 'usbconfig -d ugen0.2' \
         'usbconfig -d ugen0.2 set_config 0' 'sleep 3' 'usbconfig -d ugen0.2 show_ifdrv'; \
         do echo \"# $c\"; $c; echo \"status $?\"; done",
        "usbconfig-ugen.txt",
    ),
    // devd's events for each device as it goes away and comes back: devd
    // stopped, /dev/devctl read directly, each device's port powered off
    // and on.
    (
        "service devd onestop >/dev/null; cat /dev/devctl > /tmp/devctl & cat=$!; \
         for u in $(usbconfig | sed -n 's/^\\(ugen[0-9]*\\.[0-9]*\\):.*/\\1/p' | grep -v '\\.1$'); do \
         usbconfig -d $u power_off; sleep 2; usbconfig -d $u power_on; sleep 4; done; \
         kill $cat; cat /tmp/devctl",
        "devctl.txt",
    ),
];

/// The commands `freebsd-record --sound` captures: how FreeBSD 15.1's `sound(4)` names, describes,
/// and answers (docs/AUDIO.md section 5.2, stage A0). Each runs in its own subshell, so what one
/// loads the next sees. Nothing here plays a sound.
const SOUND_RECORDINGS: &[(&str, &str)] = &[
    // Before any sound module: what a machine with no device prints, and what exists.
    (
        "kldstat; ls /boot/kernel | grep -i 'snd\\|sound\\|hda\\|uaudio\\|pcm\\|midi'",
        "modules-available.txt",
    ),
    (
        "ls -l /dev | grep -E ' (dsp|mixer|sndstat|dsp[0-9.]*|mixer[0-9]+|midi[0-9.]*|music[0-9.]*|sequencer[0-9.]*)( |$)'; echo ---; cat /dev/sndstat; echo \"status $?\"",
        "sndstat-no-device.txt",
    ),
    (
        "mixer 2>&1; echo \"status $?\"; sndctl 2>&1; echo \"status $?\"",
        "tools-no-device.txt",
    ),
    (
        "man -w sound mixer sndctl snd_dummy snd_hda pcm sndstat 2>&1; ls /usr/share/man/man4 | grep -i 'snd\\|sound\\|pcm\\|hda\\|midi\\|uaudio'",
        "man-pages.txt",
    ),
    (
        "ls -lR /usr/tests/sys/sound 2>&1; kyua list -k /usr/tests/sys/sound/Kyuafile 2>&1",
        "kyua-sound-tests.txt",
    ),
    (
        "sysctl hw.snd; sysctl -d hw.snd",
        "sysctl-hw-snd-before.txt",
    ),
    // snd_dummy: loaded and unloaded, with devd's events.
    (
        "service devd onestop >/dev/null 2>&1; cat /dev/devctl > /tmp/devctl & cat=$!; sleep 1; kldload snd_dummy; echo \"kldload status $?\"; sleep 2; kldstat -v | grep -i -A3 'snd\\|sound'; cat /dev/sndstat; sleep 1; kldunload snd_dummy; echo \"kldunload status $?\"; sleep 2; kill $cat; echo '--- devctl'; cat /tmp/devctl; echo '--- dmesg'; dmesg | grep -i 'pcm\\|dummy\\|snd'",
        "snd-dummy-load-unload.txt",
    ),
    (
        "kldload snd_dummy; sleep 1; ls -l /dev | grep -E ' (dsp|mixer|sndstat|dsp[0-9.]*|mixer[0-9]+)( |$)'; echo ---; cat /dev/sndstat; echo ---; sndctl; echo \"status $?\"; sndctl -v 2>&1; echo \"status $?\"; sndctl -j 2>&1 | head -80; echo \"status $?\"; sndctl -h 2>&1; echo ---; mixer; echo \"status $?\"; mixer -s 2>&1; mixer -f /dev/mixer0 2>&1; mixer -o 2>&1; mixer vol=0.5 2>&1; mixer; mixer vol=-0.1 2>&1; mixer; mixer =vol 2>&1; mixer nosuch=0.5 2>&1; echo \"status $?\"; mixer -d 99 2>&1; echo \"status $?\"",
        "snd-dummy-tools.txt",
    ),
    // snd_hda: what attaches, and its trees.
    (
        "kldload snd_hda; echo \"kldload status $?\"; sleep 3; kldstat; dmesg | grep -i 'hdac\\|hdaa\\|hdacc\\|pcm\\|snd'; echo ---; cat /dev/sndstat; echo ---; ls -l /dev | grep -E ' (dsp|mixer|sndstat|dsp[0-9.]*|mixer[0-9]+)( |$)'",
        "snd-hda-attach.txt",
    ),
    (
        "kldload snd_hda; sleep 3; sysctl hw.snd; echo ---; sysctl dev.pcm; echo ---; sysctl dev.hdac dev.hdacc 2>&1",
        "snd-hda-sysctl.txt",
    ),
    (
        "kldload snd_hda; sleep 3; sysctl dev.hdaa",
        "snd-hda-hdaa-tree.txt",
    ),
    (
        "kldload snd_hda; sleep 3; sndctl; echo ---; sndctl -v 2>&1; echo ---; sndctl -j 2>&1 | head -120; echo ---; mixer; mixer -s 2>&1",
        "snd-hda-tools.txt",
    ),
    // Both drivers at once: unit numbers and the default.
    (
        "kldload snd_dummy snd_hda; sleep 3; cat /dev/sndstat; sysctl hw.snd.default_unit; sndctl 2>&1; mixer 2>&1 | head -4",
        "both-sndstat.txt",
    ),
    // The requests and file operations (tests/corpus/freebsd/sound/soundreq.c), on the default
    // unit and on `snd_dummy` (which is that unit when it is the only device).
    (
        "kldload snd_dummy 2>/dev/null; sleep 2; dmesg -c >/dev/null; /mnt/soundreq > /tmp/req.txt 2>&1; cat /tmp/req.txt; echo '## kernel messages'; dmesg",
        "soundreq-default.txt",
    ),
    (
        "kldload snd_dummy 2>/dev/null; sleep 2; dmesg -c >/dev/null; /mnt/soundreq /dev/dsp.dummy $(ls /dev/mixer[0-9]* | tail -1) > /tmp/req.txt 2>&1; cat /tmp/req.txt; echo '## kernel messages'; dmesg",
        "soundreq-dummy.txt",
    ),
    // Requests that need data moving (tests/corpus/freebsd/sound/soundflow.c): the sndstat nvlist,
    // sync groups, triggers and readiness, mmap, capture. Then a device unloaded under a channel,
    // with devd's events; then FreeBSD's own tests.
    (
        "kldload snd_dummy 2>/dev/null; sleep 2; /mnt/soundflow 2>&1",
        "soundflow.txt",
    ),
    (
        "service devd onestop >/dev/null 2>&1; kldload snd_dummy 2>/dev/null; sleep 2; cat /dev/devctl > /tmp/devctl & cat=$!; /mnt/soundflow unplug 2>&1; sleep 1; kill $cat; echo '--- devctl'; cat /tmp/devctl; echo '--- dmesg'; dmesg | tail -8",
        "soundflow-unplug.txt",
    ),
    (
        "kldload snd_dummy 2>/dev/null; sleep 2; cd /usr/tests/sys/sound && kyua test 2>&1; kyua report --verbose 2>&1 | head -120",
        "kyua-sound-results.txt",
    ),
    // Last: it sets sysctls (`verbose`, `default_unit`), which every command after it would see.
    (
        "kldload snd_dummy; sysctl hw.snd; echo ---; sysctl dev.pcm; echo ---; sysctl -d dev.pcm.0; echo ---; sysctl hw.snd.default_unit=0; sysctl hw.snd.default_unit=99; echo \"status $?\"; sysctl hw.snd.vchans_enable; sysctl hw.snd.verbose=2; dmesg | tail -20",
        "snd-dummy-sysctl.txt",
    ),
];

/// `cargo xtask --remote freebsd-record [--out DIR] [--usb]`: boots
/// FreeBSD 15.1 in bhyve with the P3 reference devices (virtio-blk, NVMe,
/// AHCI, virtio-rng) and the boot tests' (another of each disk) and
/// records how it names and describes them, for `lib/firmware/devtree`'s
/// differential tests. Writes into `DIR` (default
/// `tests/corpus/freebsd/bhyve`) on the server.
///
/// With `--usb`, it records the USB and input devices instead, twice: in
/// QEMU with the boot tier's `--usb` set (`DIR/qemu`), and in bhyve with
/// its xHCI tablet (`DIR/bhyve`). `DIR` defaults to
/// `tests/corpus/freebsd/usb`.
pub(crate) fn cmd_record(mut args: Args) -> Result<()> {
    let usb = args.take_flag("--usb");
    let sound = args.take_flag("--sound");
    if sound {
        let out = PathBuf::from(
            args.take_value("--out")?
                .unwrap_or_else(|| "tests/corpus/freebsd/sound".into()),
        );
        args.finish()?;
        if !cfg!(target_os = "freebsd") {
            return Err("freebsd-record needs bhyve: run it on the build server".into());
        }
        return record_sound(&out);
    }
    if args.take_flag("--shell-vm") {
        let out = PathBuf::from(
            args.take_value("--out")?
                .unwrap_or_else(|| "tests/corpus/freebsd/rman".into()),
        );
        args.finish()?;
        return record_shell_vm(&out);
    }
    let default = if usb {
        "tests/corpus/freebsd/usb"
    } else {
        "tests/corpus/freebsd/bhyve"
    };
    let out = PathBuf::from(args.take_value("--out")?.unwrap_or_else(|| default.into()));
    args.finish()?;
    if !cfg!(target_os = "freebsd") {
        return Err("freebsd-record needs bhyve: run it on the build server".into());
    }
    let dirs = Dirs::new();
    fs::create_dir_all(&dirs.perf)?;
    let freebsd = prepare_image(&dirs)?;
    let work = dirs.perf.join("record");
    fs::create_dir_all(&work)?;
    if usb {
        let script = script_disk(&work, USB_RECORDINGS)?;
        // QEMU emulates the CPU on a FreeBSD host: slow, but this only
        // names devices.
        let qemu = Vm {
            smp: 2,
            mem: "2G".into(),
            extra_disk: Some(script.clone()),
            usb: true,
            ..Vm::new(Vmm::Qemu, Arch::X86_64, freebsd.clone())
        };
        record(
            &qemu,
            USB_RECORDINGS,
            &work.join("qemu.log"),
            &out.join("qemu"),
        )?;
        let bhyve = Vm {
            smp: 4,
            mem: "2G".into(),
            extra_disk: Some(script),
            usb: true,
            ..Vm::new(Vmm::Bhyve, Arch::X86_64, freebsd)
        };
        return record(
            &bhyve,
            USB_RECORDINGS,
            &work.join("bhyve.log"),
            &out.join("bhyve"),
        );
    }
    let disk = script_disk(&work, RECORDINGS)?;
    let ahci = work.join("ahci.img");
    fs::File::create(&ahci)?.set_len(64 << 20)?;
    // The boot tests' read-only UFS2 disk, on virtio-blk, NVMe, and AHCI
    // (slots 7 to 9), their read-write one (slot 10), and the FAT test
    // disk (slot 11), as they attach them.
    let ufs = work.join("ufs.img");
    fs::File::create(&ufs)?.set_len(16 << 20)?;
    let vm = Vm {
        smp: 4,
        mem: "2G".into(),
        extra_disk: Some(disk),
        devices: vec![
            "5,nvme,ram=64".into(),
            format!("6,ahci-hd,{}", ahci.display()),
            format!("7,virtio-blk,{},ro", ufs.display()),
            format!("8,nvme,{},ro", ufs.display()),
            format!("9,ahci-hd,{},ro", ufs.display()),
            format!("10,virtio-blk,{}", ufs.display()),
            format!("11,virtio-blk,{},ro", ufs.display()),
        ],
        ..Vm::new(Vmm::Bhyve, Arch::X86_64, freebsd)
    };
    record(&vm, RECORDINGS, &work.join("console.log"), &out)
}

/// `freebsd-record --sound`: FreeBSD 15.1 in three machines, each recorded as [`SOUND_RECORDINGS`]
/// lists: in QEMU with no sound hardware (`DIR/qemu-nodevice`: what a machine with none prints,
/// and `snd_dummy` alone), in QEMU with an HD Audio controller and a duplex codec (`DIR/qemu-hda`,
/// the A2 vehicle: `ich9-intel-hda`, `hda-duplex`, no host sound), and in bhyve with its `hda`
/// (`DIR/bhyve-hda`). FreeBSD loads `snd_hda` by itself when it finds a controller (`devmatch`).
fn record_sound(out: &Path) -> Result<()> {
    let dirs = Dirs::new();
    fs::create_dir_all(&dirs.perf)?;
    let freebsd = prepare_image(&dirs)?;
    let work = dirs.perf.join("record-sound");
    fs::create_dir_all(&work)?;
    // The request recorder, built here (the server is FreeBSD 15.1 on amd64, as the guest is) and
    // run from the script disk, which the guest mounts at `/mnt`.
    let req = work.join("soundreq");
    util::run(
        Command::new("cc")
            .args(["-O1", "-Wall", "-o"])
            .arg(&req)
            .arg(util::root().join("tests/corpus/freebsd/sound/soundreq.c")),
    )?;
    let flow = work.join("soundflow");
    util::run(
        Command::new("cc")
            .args(["-O1", "-Wall", "-o"])
            .arg(&flow)
            .arg(util::root().join("tests/corpus/freebsd/sound/soundflow.c"))
            .arg("-lnv"),
    )?;
    let script = script_disk_with(
        &work,
        SOUND_RECORDINGS,
        &[(req, "soundreq"), (flow, "soundflow")],
    )?;
    let qemu = |devices: Vec<String>| Vm {
        smp: 2,
        mem: "2G".into(),
        extra_disk: Some(script.clone()),
        devices,
        ..Vm::new(Vmm::Qemu, Arch::X86_64, freebsd.clone())
    };
    record(
        &qemu(Vec::new()),
        SOUND_RECORDINGS,
        &work.join("qemu-nodevice.log"),
        &out.join("qemu-nodevice"),
    )?;
    let hda = [
        "-audiodev",
        "none,id=snd0",
        "-device",
        "ich9-intel-hda",
        "-device",
        "hda-duplex,audiodev=snd0",
    ]
    .map(String::from)
    .to_vec();
    record(
        &qemu(hda),
        SOUND_RECORDINGS,
        &work.join("qemu-hda.log"),
        &out.join("qemu-hda"),
    )?;
    let bhyve = Vm {
        smp: 4,
        mem: "2G".into(),
        extra_disk: Some(script),
        devices: vec!["12,hda".into()],
        ..Vm::new(Vmm::Bhyve, Arch::X86_64, freebsd)
    };
    record(
        &bhyve,
        SOUND_RECORDINGS,
        &work.join("bhyve-hda.log"),
        &out.join("bhyve-hda"),
    )
}

/// What `freebsd-record --shell-vm` captures: the resource managers
/// (`hw.bus.rman`) and each device's resources.
const RMAN_RECORDINGS: &[(&str, &str)] = &[
    ("devinfo -u", "devinfo-u.txt"),
    ("devinfo -rv", "devinfo-rv.txt"),
];

/// `freebsd-record --shell-vm [--out DIR]`: FreeBSD 15.1's installed
/// image in the boot tier's shell VMs (the boot disk on NVMe, the USB
/// set, 4 CPUs, 2 GiB), so the devices are the ones AbyssBSD's shell
/// cases see: QEMU on both architectures and bhyve, each into its own
/// directory under `DIR` (default `tests/corpus/freebsd/rman`). The
/// commands run from `rc.local`, which then powers off.
fn record_shell_vm(out: &Path) -> Result<()> {
    if !cfg!(target_os = "freebsd") {
        return Err("freebsd-record needs the build server".into());
    }
    let mut rc = String::from("#!/bin/sh\n# AbyssBSD cargo xtask freebsd-record --shell-vm\n");
    for (i, (cmd, _)) in RMAN_RECORDINGS.iter().enumerate() {
        let _ = writeln!(
            rc,
            "echo 'record: begin {i}' > /dev/console\n( {cmd} ) 2>&1 | sed 's/^/record: | /' > /dev/console\necho 'record: end' > /dev/console"
        );
    }
    rc.push_str("echo 'record: done' > /dev/console\npoweroff\n");
    for (arch, vmm, dir) in [
        (Arch::X86_64, Vmm::Qemu, "qemu-x86_64"),
        (Arch::Aarch64, Vmm::Qemu, "qemu-aarch64"),
        (Arch::X86_64, Vmm::Bhyve, "bhyve"),
    ] {
        let (image, work) = freebsd_multiuser_image(arch)?;
        let work = work.join(format!("record-{dir}"));
        fs::create_dir_all(&work)?;
        let disk = work.join("disk.img");
        crate::multiuser::copy_sparse(&image, &disk)?;
        mounted_root(&disk, &work.join("mnt"), |mnt| {
            install_files(mnt, &[("etc/rc.local", 0o755, rc.clone().into_bytes())])
        })?;
        let vm = Vm {
            smp: 4,
            mem: "2G".into(),
            nvme: true,
            usb: true,
            ..Vm::new(vmm, arch, disk)
        };
        record(
            &vm,
            RMAN_RECORDINGS,
            &work.join("console.log"),
            &out.join(dir),
        )?;
    }
    Ok(())
}

/// A UFS disk whose `run.sh` runs `commands`, framing each one's output
/// (by its index, as a command may hold quotes) for [`split_recordings`];
/// the guest's `rc.local` runs it.
fn script_disk(work: &Path, commands: &[(&str, &str)]) -> Result<PathBuf> {
    script_disk_with(work, commands, &[])
}

/// [`script_disk`], with `files` (a path, and the name it has on the disk, which the guest sees
/// under `/mnt`) copied in beside `run.sh`.
fn script_disk_with(
    work: &Path,
    commands: &[(&str, &str)],
    files: &[(PathBuf, &str)],
) -> Result<PathBuf> {
    let script_dir = work.join("disk");
    let _ = fs::remove_dir_all(&script_dir);
    fs::create_dir_all(&script_dir)?;
    for (from, name) in files {
        fs::copy(from, script_dir.join(name))?;
    }
    let mut script = String::from("#!/bin/sh\n");
    for (i, (cmd, _)) in commands.iter().enumerate() {
        let _ = writeln!(
            script,
            "echo 'record: begin {i}'\n( {cmd} ) 2>&1 | sed 's/^/record: | /'\necho 'record: end'"
        );
    }
    script.push_str("echo 'record: done'\n");
    fs::write(script_dir.join("run.sh"), script)?;
    let disk = work.join("script.img");
    let _ = fs::remove_file(&disk);
    util::run(
        Command::new("makefs")
            .args(["-t", "ffs", "-s", "16m"])
            .arg(&disk)
            .arg(&script_dir),
    )?;
    Ok(disk)
}

/// Boots `vm`, which runs a [`script_disk`], and writes each command's
/// output into `out`.
fn record(vm: &Vm, commands: &[(&str, &str)], log: &Path, out: &Path) -> Result<()> {
    let done = |line: &str| line.contains("record: done").then_some(Outcome::Passed);
    let run = vm.run_until(Duration::from_secs(1800), log, false, &done)?;
    if run.outcome != Outcome::Passed {
        return Err(format!(
            "recording incomplete ({:?}); see {}",
            run.outcome,
            log.display()
        )
        .into());
    }
    let recorded = split_recordings(&fs::read_to_string(log)?);
    fs::create_dir_all(out)?;
    for (i, (cmd, file)) in commands.iter().enumerate() {
        let text = recorded
            .get(&i.to_string())
            .ok_or_else(|| format!("no output for `{cmd}` in {}", log.display()))?;
        fs::write(out.join(file), text)?;
        eprintln!("xtask: freebsd-record: {}", out.join(file).display());
    }
    Ok(())
}

/// The output of each recorded command, by its index, from the console
/// log.
fn split_recordings(log: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut cur: Option<(String, String)> = None;
    for line in log.lines() {
        if let Some(index) = line.split("record: begin ").nth(1) {
            cur = Some((index.to_owned(), String::new()));
        } else if line.ends_with("record: end") {
            if let Some((cmd, text)) = cur.take() {
                out.insert(cmd, text);
            }
        } else if let (Some((_, text)), Some(rest)) =
            (cur.as_mut(), line.split("record: | ").nth(1))
        {
            text.push_str(rest);
            text.push('\n');
        } else if let (Some((_, text)), true) = (cur.as_mut(), line.ends_with("record: |")) {
            text.push('\n');
        }
    }
    out
}

/// Boots `disk` in the benchmark VM and returns its results.
fn run_one(disk: &Path, bench_disk: &Path, log: &Path) -> Result<Vec<(String, f64, String)>> {
    let vm = Vm {
        smp: 8,
        mem: "2G".into(),
        extra_disk: Some(bench_disk.to_path_buf()),
        // The P3 suite's NVMe disk, beside the bench disk; the same on
        // both sides. File-backed: bhyve's RAM-backed namespaces fail
        // 128 KiB reads (EIO, under FreeBSD too).
        devices: vec![format!(
            "5,nvme,{}",
            bench_disk.with_file_name("nvme.img").display()
        )],
        pin: true,
        ..Vm::new(Vmm::Bhyve, Arch::X86_64, disk.to_path_buf())
    };
    // Both kernels power off when done; stop early only on a panic.
    let panic = |line: &str| {
        (line.contains("panic:") || line.contains("fatal trap"))
            .then(|| Outcome::Failed(line.to_owned()))
    };
    let run = vm.run_until(Duration::from_secs(900), log, false, &panic)?;
    let text = fs::read_to_string(log)?;
    let results =
        parse(&text).map_err(|e| format!("{}: {e} (outcome {:?})", log.display(), run.outcome))?;
    Ok(results)
}

/// What suite `p6`'s guests run once root has logged in: as the
/// single-user suites' `rc.local` (device interrupts on CPU 0), the whole
/// suite, then power off. The bench disk is `vtbd0`, the root being on
/// NVMe.
const MULTIUSER_RUN: &str = "#!/bin/sh\n\
    rm -f /tmp/ubench\n\
    cp /mnt/ubench /tmp/ && umount /mnt\n\
    sysctl vm.pmap.pti hw.ibrs_active hw.mds_disable_state\n\
    for irq in $(vmstat -ai | awk '/virtio_pci|nvme/ { sub(/^irq/, \"\", $1); sub(/:$/, \"\", $1); print $1 }'); do\n\
    \tcpuset -l 0 -x \"$irq\"\n\
    done\n\
    /tmp/ubench p6\n\
    shutdown -p now\n";

/// The kernel's first console line: FreeBSD's message buffer banner, and
/// AbyssBSD's own.
const KERNEL_FIRST: [&str; 2] = ["---<<BOOT>>---", ") kernel"];
/// The line both kernels print before mounting the root and starting
/// init (`vfs_mountroot`).
const MOUNTROOT: &str = "Trying to mount root from ";

/// One run of suite `p6`: boots the installed root on NVMe, multi-user,
/// with the bench disk beside it; times the boot from the console
/// (`boot.kernel`, the kernel's first line to the serial console's
/// `login:`; `boot.rc`, the root mount, where init starts, to it); logs
/// in as root and runs [`MULTIUSER_RUN`].
fn run_multiuser(disk: &Path, bench_disk: &Path, log: &Path) -> Result<Vec<(String, f64, String)>> {
    let vm = Vm {
        smp: 8,
        mem: "2G".into(),
        nvme: true,
        extra_disk: Some(bench_disk.to_path_buf()),
        pin: true,
        ..Vm::new(Vmm::Bhyve, Arch::X86_64, disk.to_path_buf())
    };
    let mut session = crate::expect::Session::start(vm, log)?;
    let mut boot = || -> Result<(Duration, Duration)> {
        let minute = Duration::from_secs(60);
        session.expect_any(&KERNEL_FIRST, minute)?;
        let kernel = std::time::Instant::now();
        session.expect(MOUNTROOT, minute)?;
        let root = std::time::Instant::now();
        session.expect("login: ", Duration::from_secs(300))?;
        let login = std::time::Instant::now();
        session.send("root\n")?;
        session.expect(crate::multiuser::ROOT_PROMPT, minute)?;
        session.send("mount -o ro /dev/vtbd0 /mnt && sh /mnt/run.sh\n")?;
        Ok((login - kernel, login - root))
    };
    let times = boot();
    // The suite takes minutes; then the guest powers itself off.
    let exited = session.finish(Duration::from_secs(1800))?;
    let (kernel, rc) = times?;
    let text = fs::read_to_string(log)?;
    let mut results =
        parse(&text).map_err(|e| format!("{}: {e} (exited: {exited})", log.display()))?;
    for (name, d) in [("boot.kernel", kernel), ("boot.rc", rc)] {
        results.push((name.to_owned(), d.as_nanos() as f64, "ns".to_owned()));
    }
    Ok(results)
}

/// Extracts `kbench <name> <value> <unit>` lines between `kbench begin` and
/// `kbench end`.
fn parse(log: &str) -> Result<Vec<(String, f64, String)>> {
    let mut results = Vec::new();
    let (mut begun, mut ended) = (false, false);
    for line in log.lines() {
        let Some(at) = line.find("kbench ") else {
            continue;
        };
        let words: Vec<&str> = line[at..].split_whitespace().collect();
        match words.as_slice() {
            ["kbench", "begin", ..] => begun = true,
            ["kbench", "end", ..] => ended = true,
            ["kbench", name, value, unit] if begun && !ended => {
                let v: f64 = value
                    .parse()
                    .map_err(|_| format!("bad value in `{line}`"))?;
                results.push(((*name).to_owned(), v, (*unit).to_owned()));
            }
            _ => {}
        }
    }
    if !begun || !ended {
        return Err("benchmark output incomplete".into());
    }
    Ok(results)
}

/// Host facts for the record.
fn environment(rev: &str) -> String {
    let run = |c: &mut Command| util::output(c).unwrap_or_else(|e| format!("({e})\n"));
    let mut s = format!("abyss revision: {rev}\n");
    s += &run(Command::new("uname").arg("-a"));
    s += &run(Command::new("sysctl").args(["hw.model", "hw.ncpu", "hw.physmem"]));
    s += &run(Command::new("pkg").args(["query", "%n-%v", "edk2-bhyve"]));
    // The microcode revision, when cpuctl(4) is loaded.
    s += &run(Command::new("doas").args(["cpucontrol", "-m", "0x8b", "/dev/cpuctl0"]));
    s
}

/// One benchmark's comparison.
#[derive(Debug)]
struct Row {
    name: String,
    unit: String,
    freebsd: f64,
    abyss: f64,
    ratio: f64,
    ci: (f64, f64),
    cv: f64,
    verdict: Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Pass,
    Win,
    /// Over the bound: a diagnostic (components gate, ADR-0014).
    Slower,
    /// FreeBSD's own noise is too high to resolve the bound.
    Noisy,
    /// Only one side reported it.
    Missing,
}

struct Report {
    rows: Vec<Row>,
}

impl Report {
    fn new(
        samples: &BTreeMap<String, BTreeMap<Side, Vec<f64>>>,
        units: &BTreeMap<String, String>,
    ) -> Self {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let rows = samples
            .iter()
            .map(|(name, sides)| {
                let empty = Vec::new();
                let f = sides.get(&Side::FreeBsd).unwrap_or(&empty);
                let a = sides.get(&Side::Abyss).unwrap_or(&empty);
                let unit = units.get(name).cloned().unwrap_or_default();
                if f.is_empty() || a.is_empty() {
                    return Row {
                        name: name.clone(),
                        unit,
                        freebsd: median(f),
                        abyss: median(a),
                        ratio: f64::NAN,
                        ci: (f64::NAN, f64::NAN),
                        cv: cv(f),
                        verdict: Verdict::Missing,
                    };
                }
                let (fm, am) = (median(f), median(a));
                let ratio = am / fm;
                let ci = bootstrap_ci(f, a, &mut rng);
                let cv = cv(f);
                let verdict = if cv > MAX_CV {
                    Verdict::Noisy
                } else if ratio > BOUND {
                    Verdict::Slower
                } else if ci.1 < 1.0 {
                    Verdict::Win
                } else {
                    Verdict::Pass
                };
                Row {
                    name: name.clone(),
                    unit,
                    freebsd: fm,
                    abyss: am,
                    ratio,
                    ci,
                    cv,
                    verdict,
                }
            })
            .collect();
        Self { rows }
    }

    /// Each component's benchmarks and the geometric mean of their ratios,
    /// and whether any of them is missing (ADR-0014).
    fn components(&self) -> Vec<(String, usize, f64, bool)> {
        let mut by: BTreeMap<&str, (usize, f64, bool)> = BTreeMap::new();
        for r in &self.rows {
            let e = by.entry(component(&r.name)).or_default();
            if r.verdict == Verdict::Missing || !(r.ratio.is_finite() && r.ratio > 0.0) {
                e.2 = true;
            } else {
                e.0 += 1;
                e.1 += r.ratio.ln();
            }
        }
        by.into_iter()
            .map(|(c, (n, logs, missing))| {
                (c.to_owned(), n, (logs / n.max(1) as f64).exp(), missing)
            })
            .collect()
    }

    /// Components over the bound or missing a benchmark: what fails a run.
    fn failures(&self) -> usize {
        self.components()
            .iter()
            .filter(|(_, _, geo, missing)| *geo > BOUND || *missing)
            .count()
    }

    /// FreeBSD's side alone, for `--freebsd-only`.
    fn render_baseline(&self, suite: &str, runs: usize) -> String {
        let mut s = format!(
            "perf suite {suite}, FreeBSD {RELEASE} baseline, bhyve, {runs} runs\n\
             noisy = CV > {:.0}%\n\n",
            MAX_CV * 100.0
        );
        let _ = writeln!(s, "{:<22} {:>14} {:>6}", "benchmark", "FreeBSD", "CV");
        for r in &self.rows {
            let _ = writeln!(
                s,
                "{:<22} {:>14} {:>5.1}%",
                r.name,
                format!("{:.1} {}", r.freebsd, r.unit),
                r.cv * 100.0
            );
        }
        s
    }

    fn render(&self, suite: &str, rev: &str, runs: usize) -> String {
        self.render_titled(&format!(
            "perf suite {suite}, AbyssBSD {rev} vs FreeBSD {RELEASE}, bhyve, {runs} runs per side"
        ))
    }

    /// The report, under `title`.
    fn render_titled(&self, title: &str) -> String {
        let mut s = format!(
            "{title}\n\
             ratio = median(AbyssBSD) / median(FreeBSD); pass <= {BOUND:.2}; \
             noisy = FreeBSD CV > {:.0}%\n\n",
            MAX_CV * 100.0
        );
        let _ = writeln!(
            s,
            "{:<22} {:>14} {:>14} {:>7}  {:<15} {:>6}  verdict",
            "benchmark", "FreeBSD", "AbyssBSD", "ratio", "95% CI", "CV"
        );
        for r in &self.rows {
            let _ = writeln!(
                s,
                "{:<22} {:>14} {:>14} {:>7.3}  [{:.3}, {:.3}] {:>5.1}%  {:?}",
                r.name,
                format!("{:.1} {}", r.freebsd, r.unit),
                format!("{:.1} {}", r.abyss, r.unit),
                r.ratio,
                r.ci.0,
                r.ci.1,
                r.cv * 100.0,
                r.verdict
            );
        }
        let ratios: Vec<f64> = self
            .rows
            .iter()
            .map(|r| r.ratio)
            .filter(|r| r.is_finite() && *r > 0.0)
            .collect();
        let geo = (ratios.iter().map(|r| r.ln()).sum::<f64>() / ratios.len().max(1) as f64).exp();
        let count = |v: Verdict| self.rows.iter().filter(|r| r.verdict == v).count();
        let _ = writeln!(
            s,
            "\ngeometric mean ratio {geo:.3}; {} pass, {} win, {} slower, {} noisy, {} missing",
            count(Verdict::Pass),
            count(Verdict::Win),
            count(Verdict::Slower),
            count(Verdict::Noisy),
            count(Verdict::Missing)
        );
        let _ = writeln!(s, "\ncomponents (gate: geometric mean <= {BOUND:.2}):");
        for (c, n, geo, missing) in self.components() {
            let verdict = if missing {
                "FAIL (missing)"
            } else if geo > BOUND {
                "FAIL"
            } else {
                "pass"
            };
            let _ = writeln!(s, "{c:<22} {n:>3} benchmarks {geo:>7.3}  {verdict}");
        }
        s
    }
}

/// The component a benchmark measures (ADR-0014): its name's first part,
/// or for file systems its first two (`fs.ufs.create` is `fs.ufs`).
fn component(name: &str) -> &str {
    let mut ends = name.match_indices('.').map(|(i, _)| i);
    let first = ends.next().unwrap_or(name.len());
    if &name[..first] == "fs" {
        &name[..ends.next().unwrap_or(name.len())]
    } else {
        &name[..first]
    }
}

fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

/// Coefficient of variation (sample standard deviation over the mean).
fn cv(v: &[f64]) -> f64 {
    if v.len() < 2 {
        return 0.0;
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<f64>() / n;
    let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    var.sqrt() / mean
}

/// The 95% percentile-bootstrap interval of median(a) / median(f).
fn bootstrap_ci(f: &[f64], a: &[f64], rng: &mut Rng) -> (f64, f64) {
    let mut resample = |v: &[f64]| {
        let r: Vec<f64> = (0..v.len()).map(|_| v[rng.below(v.len())]).collect();
        median(&r)
    };
    let mut ratios: Vec<f64> = (0..BOOTSTRAP).map(|_| resample(a) / resample(f)).collect();
    ratios.sort_by(f64::total_cmp);
    (
        ratios[BOOTSTRAP * 25 / 1000],
        ratios[BOOTSTRAP * 975 / 1000 - 1],
    )
}

/// xorshift64*: reproducible resampling.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let x = self.0.wrapping_mul(0x2545_f491_4f6c_dd1d);
        usize::try_from(x % n as u64).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_between_markers() {
        let log = "boot noise\nkbench mtx.t1 1.0 ns/op\n\
                   kbench begin p2 cpus=8\nkbench mtx.t1 18.250 ns/op\n\
                   [  1.0] kbench callout.latency.p50 4164 ns\nkbench end p2\n\
                   kbench late 1 ns\n";
        let r = parse(log).unwrap();
        assert_eq!(
            r,
            vec![
                ("mtx.t1".to_owned(), 18.25, "ns/op".to_owned()),
                ("callout.latency.p50".to_owned(), 4164.0, "ns".to_owned()),
            ]
        );
        assert!(parse("kbench begin p2\n").is_err());
    }

    #[test]
    fn statistics() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), 2.5);
        assert!(cv(&[10.0, 10.0, 10.0]) < 1e-12);
        let f = [100.0, 101.0, 99.0, 100.5, 99.5];
        let a = [90.0, 91.0, 89.0, 90.5, 89.5];
        let (lo, hi) = bootstrap_ci(&f, &a, &mut Rng(1));
        assert!(lo <= 0.9 && (0.9..1.0).contains(&hi), "({lo}, {hi})");
    }

    #[test]
    fn components_gate() {
        assert_eq!(component("fs.ufs.seq_read.warm"), "fs.ufs");
        assert_eq!(component("malloc.hit.t1"), "malloc");
        assert_eq!(component("solo"), "solo");
        let mut s = BTreeMap::new();
        let mut units = BTreeMap::new();
        let mut add = |name: &str, f: f64, a: f64| {
            let e: &mut BTreeMap<Side, Vec<f64>> = s.entry(name.to_owned()).or_default();
            e.insert(Side::FreeBsd, vec![f, f, f]);
            e.insert(Side::Abyss, vec![a, a, a]);
            units.insert(name.to_owned(), "ns".to_owned());
        };
        // One slow microbenchmark, the component well ahead: a pass.
        add("fs.x.slow", 100.0, 110.0);
        add("fs.x.fast", 100.0, 80.0);
        // Over overall: a failure.
        add("vm.a", 100.0, 105.0);
        add("vm.b", 100.0, 101.0);
        let r = Report::new(&s, &units);
        assert_eq!(r.failures(), 1);
        let c = r.components();
        assert_eq!(c[0].0, "fs.x");
        assert!(c[0].2 < 1.0 && c[1].2 > BOUND);
    }

    #[test]
    fn verdicts() {
        let mut s = BTreeMap::new();
        let mut units = BTreeMap::new();
        let mut add = |name: &str, f: &[f64], a: &[f64]| {
            let e: &mut BTreeMap<Side, Vec<f64>> = s.entry(name.to_owned()).or_default();
            e.insert(Side::FreeBsd, f.to_vec());
            e.insert(Side::Abyss, a.to_vec());
            units.insert(name.to_owned(), "ns".to_owned());
        };
        add("same", &[100.0, 100.1, 99.9], &[100.0, 100.1, 99.9]);
        add("slow", &[100.0, 100.1, 99.9], &[110.0, 110.1, 109.9]);
        add("fast", &[100.0, 100.1, 99.9], &[50.0, 50.1, 49.9]);
        add("noisy", &[50.0, 100.0, 150.0], &[100.0, 100.0, 100.0]);
        let r = Report::new(&s, &units);
        let v: Vec<_> = r
            .rows
            .iter()
            .map(|r| (r.name.as_str(), r.verdict))
            .collect();
        assert_eq!(
            v,
            [
                ("fast", Verdict::Win),
                ("noisy", Verdict::Noisy),
                ("same", Verdict::Pass),
                ("slow", Verdict::Slower),
            ]
        );
        // One component (each name its own), "slow" over the bound.
        assert_eq!(r.failures(), 1);
    }

    #[test]
    fn checksum_formats() {
        let dir = std::env::temp_dir().join(format!("abyss-perf-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sums = dir.join("CHECKSUM");
        fs::write(&sums, "SHA256 (x.xz) = abc\n").unwrap();
        // Lookup works; the hash itself is checked with sha256(1) on FreeBSD.
        assert!(verify(&dir.join("nope"), "y.xz", &sums).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
