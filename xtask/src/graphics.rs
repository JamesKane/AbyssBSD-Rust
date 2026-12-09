// SPDX-License-Identifier: BSD-2-Clause
//! The graphics acceptance run (docs/GRAPHICS.md §14, `tests/graphics`):
//! boots a prepared installed root in QEMU, starts stock Sway from the
//! FreeBSD 15.1 packages on the card, and takes the capture with `grim`.
//!
//! The root is a development image (`--root board`, with room for
//! packages and the harness's key); `--install` adds the packages the
//! first time. Without it the run is on a snapshot, so the image stays
//! as it was. The checks are what the capture's log must say: Sway's
//! renderer and a successful commit, and glmark2's renderer.
//!
//! With `--virtio-gpu` the card is `vtgpu`'s, a second display. `grim` reads
//! the compositor's own buffer, so the run also asks QEMU what that display
//! shows, and compares the two: only that says the pixels reached it.
//!
//! With `--igt` the run is instead igt-gpu-tools' driver-independent tests on
//! `virtio-gpu`, alone (no VGA), and passes if every failure is one listed in
//! `tests/graphics/igt/known-failures.txt` and every listed one still fails.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::arch::Arch;
use crate::cli::Args;
use crate::qemu::{Net, Vm, Vmm};
use crate::qmp::{Ppm, Qmp};
use crate::util::{self, Result};

const PACKAGES: &str = "sway foot fastfetch glmark2 grim seatd mesa-dri mesa-libs dejavu";

/// The guest's environment for Wayland clients, as `run-sway.sh` leaves it.
const WAYLAND_ENV: &str = "XDG_RUNTIME_DIR=/var/run/xdg WAYLAND_DISPLAY=wayland-1";

/// The cases of an igt run that are not as the list of known failures says:
/// new failures, and listed ones that did not fail.
fn igt_surprises(results: &str, known: &str) -> (Vec<String>, Vec<String>) {
    let known: Vec<&str> = known
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let failed: Vec<&str> = results
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, r)| !matches!(*r, "SUCCESS" | "SKIP"))
        .map(|(case, _)| case)
        .collect();
    let only = |a: &[&str], b: &[&str]| {
        a.iter()
            .filter(|c| !b.contains(c))
            .map(|c| (*c).to_string())
            .collect()
    };
    (only(&failed, &known), only(&known, &failed))
}

/// Runs the igt tests in the guest and judges them.
fn igt(guest: &Guest, root: &Path, out: &Path, install: bool) -> Result<()> {
    if install {
        eprintln!("xtask: installing igt-gpu-tools");
        util::run(
            &mut guest
                .ssh("env ASSUME_ALWAYS_YES=yes IGNORE_OSVERSION=yes pkg install -y igt-gpu-tools"),
        )?;
    }
    guest.scp_to(&[&root.join("tests/graphics/igt/run.sh")])?;
    eprintln!("xtask: running igt");
    let results = guest
        .out("sh /root/run.sh")
        .ok_or("the igt run did not finish")?;
    fs::write(out.join("igt-results.txt"), &results)?;
    guest.scp_from("/root/igt-*.log", out)?;
    let count = |r: &str| results.lines().filter(|l| l.ends_with(r)).count();
    let (passed, skipped) = (count(" SUCCESS"), count(" SKIP"));
    let known = fs::read_to_string(root.join("tests/graphics/igt/known-failures.txt"))?;
    let (new, gone) = igt_surprises(&results, &known);
    println!(
        "igt: {passed} passed, {skipped} skipped, {} failed",
        results.lines().count() - passed - skipped
    );
    for case in &new {
        println!("FAIL: {case}");
    }
    for case in &gone {
        println!("listed as failing, but did not: {case}");
    }
    if passed == 0 || !new.is_empty() || !gone.is_empty() {
        return Err("the igt run is not as expected".into());
    }
    Ok(())
}

/// Asks the guest to power off and waits: a machine killed instead is a
/// power cut, which costs an image that keeps its changes (`--install`) the
/// files not yet on disk.
fn power_off(guest: &Guest, mut machine: Machine, secs: u64) -> Result<()> {
    let _ = guest.out("poweroff");
    wait_for("the guest to power off", secs, || {
        matches!(machine.0.try_wait(), Ok(Some(_)))
    })
}

/// How what a display device shows compares with what was drawn.
#[derive(Debug, PartialEq, Eq)]
struct Shown {
    /// Pixels in the picture; 0 if the sizes differ.
    pixels: usize,
    /// Pixels that changed between the device's two pictures.
    moving: usize,
    /// Pixels outside the rectangle holding those that are not as drawn.
    wrong: usize,
}

impl Shown {
    fn new(drawn: &Ppm, first: &Ppm, later: &Ppm) -> Self {
        let size = |p: &Ppm| (p.width, p.height);
        if size(drawn) != size(first) || size(first) != size(later) {
            return Self {
                pixels: 0,
                moving: 0,
                wrong: 1,
            };
        }
        let at = |p: &Ppm, i: usize| p.rgb.get(i * 3..i * 3 + 3).map(<[u8]>::to_vec);
        let (w, pixels) = (drawn.width.max(1), drawn.width * drawn.height);
        let moved: Vec<(usize, usize)> = (0..pixels)
            .filter(|&i| at(first, i) != at(later, i))
            .map(|i| (i % w, i / w))
            .collect();
        let x = moved.iter().map(|p| p.0);
        let y = moved.iter().map(|p| p.1);
        let (x0, x1) = (x.clone().min().unwrap_or(w), x.max().unwrap_or(0));
        let (y0, y1) = (y.clone().min().unwrap_or(pixels), y.max().unwrap_or(0));
        let wrong = (0..pixels)
            .filter(|&i| {
                let (x, y) = (i % w, i / w);
                !((x0..=x1).contains(&x) && (y0..=y1).contains(&y)) && at(drawn, i) != at(first, i)
            })
            .count();
        Self {
            pixels,
            moving: moved.len(),
            wrong,
        }
    }
}

/// How to reach the guest: key only, never a password prompt.
struct Guest {
    port: u16,
    key: PathBuf,
}

impl Guest {
    fn options(&self, cmd: &mut Command, port_flag: &str) {
        cmd.args(["-i"])
            .arg(&self.key)
            .args([port_flag, &self.port.to_string()])
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "PasswordAuthentication=no",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "LogLevel=ERROR",
                "-o",
                "ConnectTimeout=10",
            ]);
    }

    fn ssh(&self, script: &str) -> Command {
        let mut c = Command::new("ssh");
        self.options(&mut c, "-p");
        c.arg("root@127.0.0.1").arg(script);
        c
    }

    /// The script's output, or `None` if it failed.
    fn out(&self, script: &str) -> Option<String> {
        let o = self.ssh(script).stderr(Stdio::null()).output().ok()?;
        o.status
            .success()
            .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
    }

    fn scp_to(&self, files: &[&Path]) -> Result<()> {
        let mut c = Command::new("scp");
        self.options(&mut c, "-P");
        c.args(files).arg("root@127.0.0.1:/root/");
        util::run(&mut c)
    }

    fn scp_from(&self, remote: &str, local: &Path) -> Result<()> {
        let mut c = Command::new("scp");
        self.options(&mut c, "-P");
        c.arg(format!("root@127.0.0.1:{remote}")).arg(local);
        util::run(&mut c)
    }
}

/// Kills the machine, which is this run's own child, when dropped.
struct Machine(Child);

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(what: &str, secs: u64, mut ok: impl FnMut() -> bool) -> Result<()> {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Err(format!("timed out after {secs} s waiting for {what}").into())
}

pub(crate) fn cmd(mut args: Args) -> Result<()> {
    let arch = Arch::one_from_args(&mut args)?;
    let disk = args.take_value("--disk")?.ok_or("--disk IMAGE")?;
    let key = args.take_value("--key")?.ok_or("--key PRIVATE_KEY")?;
    let out = PathBuf::from(
        args.take_value("--out")?
            .unwrap_or_else(|| "build/graphics".into()),
    );
    let install = args.take_flag("--install");
    let run_igt = args.take_flag("--igt");
    // arm64: an SMMU in front of the PCIe root complex.
    let iommu = args.take_flag("--iommu");
    let virtio_gpu = args.take_flag("--virtio-gpu") || run_igt;
    // Under emulation (arm64 on an x86 host) everything takes far longer.
    let slow: u64 = if cfg!(target_arch = "x86_64") && arch == Arch::Aarch64 {
        6
    } else {
        1
    };
    args.finish()?;
    if crate::qemu::skip_test("graphics", Vmm::Qemu, arch) {
        return Ok(());
    }
    fs::create_dir_all(&out)?;
    let root = util::root();
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let qmp = std::env::temp_dir().join(format!("abyss-gfx-{}.qmp", std::process::id()));
    let vm = Vm {
        net: Some(Net::User {
            forwards: vec![(port, 22)],
        }),
        smp: 4,
        mem: "4G".into(),
        iommu,
        qmp: Some(qmp.clone()),
        ..Vm::new(Vmm::Qemu, arch, PathBuf::from(&disk))
    };
    let mut vm = vm;
    // The tests take the first card there is.
    vm.no_vga = run_igt;
    if virtio_gpu {
        vm.devices
            .extend(["-device".into(), "virtio-gpu-pci,id=gpu0".into()]);
    }
    let mut cmd = vm.command()?;
    vm.serial(
        &mut cmd,
        &format!("file:{}", out.join("serial.log").display()),
    );
    if !install {
        cmd.arg("-snapshot");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    eprintln!("xtask: starting QEMU ({arch}); ssh on localhost:{port}");
    let machine = Machine(cmd.spawn()?);
    let guest = Guest {
        port,
        key: PathBuf::from(&key),
    };
    wait_for("ssh", 300 * slow, || guest.out("true").is_some())?;
    if run_igt {
        let judged = igt(&guest, &root, &out, install);
        power_off(&guest, machine, 120 * slow)?;
        judged?;
        println!("graphics: {arch}: PASS");
        return Ok(());
    }
    guest.scp_to(&[
        &root.join("tests/graphics/sway.conf"),
        &root.join("tests/graphics/run-sway.sh"),
    ])?;
    if install {
        eprintln!("xtask: installing packages");
        let s = format!("env ASSUME_ALWAYS_YES=yes IGNORE_OSVERSION=yes pkg install -y {PACKAGES}");
        util::run(&mut guest.ssh(&s))?;
    }
    // The firmware's framebuffer is card0 and the virtio GPU card1.
    let card = u32::from(virtio_gpu);
    guest
        .out(&format!(
            "chmod +x /root/run-sway.sh; (WLR_DRM_DEVICES=/dev/dri/card{card} nohup /root/run-sway.sh >/dev/null 2>&1 &)"
        ))
        .ok_or("could not start run-sway.sh")?;
    wait_for("the compositor and its clients", 240 * slow, || {
        guest
            .out("pgrep glmark2-es2-wayland >/dev/null && pgrep foot >/dev/null && echo up")
            .is_some_and(|o| o.contains("up"))
    })?;
    // Let a few frames draw, then capture as the acceptance does.
    std::thread::sleep(Duration::from_secs(15 * slow));
    let shot = out.join(format!("accept-{arch}.png"));
    guest
        .out(&format!("{WAYLAND_ENV} grim /root/accept.png"))
        .ok_or("grim failed")?;
    guest.scp_from("/root/accept.png", &shot)?;
    // What the compositor drew, and two looks a second apart at what the
    // device shows of it.
    let shown = virtio_gpu
        .then(|| -> Result<Shown> {
            guest
                .out(&format!("{WAYLAND_ENV} grim -t ppm /root/drawn.ppm"))
                .ok_or("grim failed")?;
            let drawn = out.join("drawn.ppm");
            guest.scp_from("/root/drawn.ppm", &drawn)?;
            let mut q = Qmp::connect(&qmp)?;
            let (first, later) = (out.join("device.ppm"), out.join("device-later.ppm"));
            q.screendump_of("gpu0", &first)?;
            std::thread::sleep(Duration::from_secs(slow));
            q.screendump_of("gpu0", &later)?;
            let load = |p: &Path| -> Result<Ppm> { Ppm::parse(&fs::read(p)?) };
            Ok(Shown::new(&load(&drawn)?, &load(&first)?, &load(&later)?))
        })
        .transpose()?;
    let log = guest
        .out("cat /var/log/sway.log")
        .ok_or("no /var/log/sway.log")?;
    fs::write(out.join("sway.log"), &log)?;
    let gl = guest
        .out(&format!(
            "{WAYLAND_ENV} glmark2-es2-wayland -b jellyfish:duration=2 2>&1 | grep -E 'GL_RENDERER|FPS'"
        ))
        .unwrap_or_default();
    fs::write(out.join("glmark2.txt"), &gl)?;

    let png = fs::read(&shot)?;
    let checks = [
        (
            "the capture is a PNG of a drawn screen",
            png.starts_with(b"\x89PNG") && png.len() > 40_000,
        ),
        (
            "Sway used the pixman renderer",
            log.contains("Creating pixman renderer"),
        ),
        (
            "Sway's modeset commit succeeded",
            log.contains("Commit of 1 outputs succeeded"),
        ),
        ("glmark2 drew on llvmpipe", gl.contains("llvmpipe")),
    ];
    // The jellyfish moves; everything else stands still, and must be on the
    // device as drawn.
    let device = shown.map(|s| {
        println!(
            "device: {} pixels moving, {} still ones differ from what was drawn",
            s.moving, s.wrong
        );
        [
            ("the device's picture keeps changing", s.moving > 0),
            ("the device shows what was drawn", s.wrong * 100 < s.pixels),
        ]
    });
    let mut failed = false;
    for (what, ok) in checks.into_iter().chain(device.into_iter().flatten()) {
        println!("{}: {what}", if ok { "ok" } else { "FAIL" });
        failed |= !ok;
    }
    if let Some(l) = gl.lines().find(|l| l.contains("GL_RENDERER")) {
        println!("{}", l.trim());
    }
    println!("capture: {}", shot.display());
    let off = power_off(&guest, machine, 120 * slow);
    let _ = fs::remove_file(&qmp);
    if failed {
        return Err("the graphics acceptance run failed".into());
    }
    off?;
    println!("graphics: {arch}: PASS");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Shown;
    use crate::qmp::Ppm;

    fn picture(pixels: [u8; 4]) -> Ppm {
        Ppm {
            width: 4,
            height: 1,
            rgb: pixels.iter().flat_map(|&p| [p; 3]).collect(),
        }
    }

    #[test]
    fn a_new_failure_and_a_listed_pass_are_both_surprises() {
        let results = "a SUCCESS\nb/x FAIL\nc CRASH\nd SKIP\n";
        let (new, gone) = super::igt_surprises(results, "# why\nc dies\nd fails\n");
        assert_eq!(
            (new, gone),
            (vec!["b/x".to_string()], vec!["d".to_string()])
        );
    }

    #[test]
    fn a_stale_still_pixel_is_wrong_and_a_moving_one_is_not() {
        let drawn = picture([1, 2, 9, 4]);
        let shown = Shown::new(&drawn, &picture([1, 2, 7, 4]), &picture([1, 2, 8, 4]));
        assert_eq!((shown.moving, shown.wrong), (1, 0));
        let stale = Shown::new(&drawn, &picture([5, 2, 7, 4]), &picture([5, 2, 8, 4]));
        assert_eq!(stale.wrong, 1);
        let frozen = Shown::new(&drawn, &drawn, &drawn);
        assert_eq!((frozen.moving, frozen.wrong), (0, 0));
    }
}
