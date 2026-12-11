// SPDX-License-Identifier: BSD-2-Clause
//! Running images under QEMU (both architectures) or bhyve (amd64, on a
//! FreeBSD host), interactively or captured for tests.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::arch::Arch;
use crate::build;
use crate::cli::Args;
use crate::image;
use crate::util::{self, Result};

/// Firmware search paths: Fedora, Debian/Ubuntu, FreeBSD, QEMU's own.
const X86_64_CODE: &[&str] = &[
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/local/share/qemu/edk2-x86_64-code.fd",
    "/usr/share/qemu/edk2-x86_64-code.fd",
];
const X86_64_VARS: &[&str] = &[
    "/usr/share/edk2/ovmf/OVMF_VARS.fd",
    "/usr/share/OVMF/OVMF_VARS.fd",
    "/usr/share/OVMF/OVMF_VARS_4M.fd",
    "/usr/local/share/qemu/edk2-i386-vars.fd",
    "/usr/share/qemu/edk2-i386-vars.fd",
];
const AARCH64_CODE: &[&str] = &[
    // The silent build keeps firmware debug chatter out of test logs.
    "/usr/share/edk2/aarch64/QEMU_EFI-silent-pflash.raw",
    "/usr/share/edk2/aarch64/QEMU_EFI-pflash.raw",
    "/usr/share/AAVMF/AAVMF_CODE.fd",
    "/usr/local/share/qemu/edk2-aarch64-code.fd",
    "/usr/share/qemu/edk2-aarch64-code.fd",
];
const AARCH64_VARS: &[&str] = &[
    "/usr/share/edk2/aarch64/vars-template-pflash.raw",
    "/usr/share/AAVMF/AAVMF_VARS.fd",
    "/usr/local/share/qemu/edk2-arm-vars.fd",
    "/usr/share/qemu/edk2-arm-vars.fd",
];

/// The SMBIOS strings test machines carry, which kernel/src/kenv.rs's
/// test expects in the kernel environment.
const SMBIOS_ARGS: &[&str] = &[
    "-smbios",
    "type=0,vendor=AbyssBSD Firmware,version=7.1,date=11/10/2026,release=7.1",
    "-smbios",
    "type=1,manufacturer=AbyssBSD Project,product=Abyss Test Machine,version=1.0,\
     serial=ABYSS-0001,uuid=4abe6a8f-1c2d-4e5f-8a9b-0c1d2e3f4a5b,sku=T1,family=Test",
    "-smbios",
    "type=2,manufacturer=AbyssBSD Project,product=Abyss Test Board,version=2.0",
    "-smbios",
    "type=3,manufacturer=AbyssBSD Project,version=3.0",
];
const BHYVE_CODE: &str = "/usr/local/share/uefi-firmware/BHYVE_UEFI_CODE.fd";
const BHYVE_VARS: &str = "/usr/local/share/uefi-firmware/BHYVE_UEFI_VARS.fd";

/// Which hypervisor runs the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Vmm {
    Qemu,
    /// bhyve, through `doas`; amd64 guests on FreeBSD hosts only.
    Bhyve,
}

impl Vmm {
    pub(crate) fn parse(s: &str) -> Result<Self> {
        match s {
            "qemu" => Ok(Self::Qemu),
            "bhyve" => Ok(Self::Bhyve),
            _ => Err(format!("unknown VMM `{s}` (qemu, bhyve)").into()),
        }
    }

    /// Whether this host can run the VMM for `arch`.
    pub(crate) fn available(self, arch: Arch) -> bool {
        match self {
            Self::Qemu => true,
            Self::Bhyve => cfg!(target_os = "freebsd") && arch == Arch::X86_64,
        }
    }
}

/// Why no test runs an `arch` guest under `vmm`, if none does.
///
/// None is off now. aarch64 in QEMU was, from 2026-12-01 to 2026-12-02,
/// for the race in QEMU 10.1 and 10.2 that sent a guest's device accesses
/// astray under its emulated CPUs (docs/BUILD-AND-TEST.md, "QEMU 10.1 and
/// 10.2"); QEMU 11 does not have it. To turn a guest's tests off again,
/// match it here. `cargo xtask run` is not a test and is not affected.
fn tests_off(vmm: Vmm, arch: Arch) -> Option<&'static str> {
    let _ = (vmm, arch);
    None
}

/// [`skip_test`] without the message, for making lists of tests.
pub(crate) fn tests_off_for(vmm: Vmm, arch: Arch) -> bool {
    tests_off(vmm, arch).is_some()
}

/// Whether the test `what` is off for `arch` under `vmm`, saying so if it
/// is. Every command that tests a guest asks before starting one.
pub(crate) fn skip_test(what: &str, vmm: Vmm, arch: Arch) -> bool {
    let why = tests_off(vmm, arch);
    if let Some(why) = why {
        println!("== {what}: skipped, {why}");
    }
    why.is_some()
}

/// One virtual machine to start.
#[derive(Debug)]
pub(crate) struct Vm {
    pub(crate) vmm: Vmm,
    pub(crate) arch: Arch,
    pub(crate) disk: PathBuf,
    /// The boot disk is an NVMe controller's namespace, not virtio-blk.
    pub(crate) nvme: bool,
    /// x86_64: no VGA, so the firmware has no framebuffer to leave behind.
    pub(crate) no_vga: bool,
    /// A `virtio-gpu` with the host's Vulkan behind it (Venus): its memory
    /// is shared with the host, and the host draws on its own display
    /// (`egl-headless`). Needs a host GPU.
    pub(crate) venus: bool,
    pub(crate) smp: u32,
    pub(crate) mem: String,
    pub(crate) gdb: bool,
    pub(crate) display: bool,
    /// aarch64: firmware runs at EL2 (`virtualization=on`), so the kernel
    /// takes its EL2 entry path.
    pub(crate) el2: bool,
    /// aarch64: an SMMUv3 in front of the PCIe root complex
    /// (`iommu=smmuv3`), with every virtio device behind it
    /// (`iommu_platform=on`; docs/IOMMU.md §6).
    pub(crate) iommu: bool,
    /// Attach the devices tests report through: `isa-debug-exit` on x86,
    /// semihosting on aarch64.
    pub(crate) test_devices: bool,
    /// Let a guest reset restart the machine instead of ending QEMU.
    pub(crate) allow_reset: bool,
    /// A second raw disk (bhyve slot 4, or a second virtio-blk on QEMU).
    pub(crate) extra_disk: Option<PathBuf>,
    /// bhyve: pin vCPU *i* to host CPU [`PIN_STRIDE`]` * i`, one per
    /// physical core (docs/PERFORMANCE.md §3).
    pub(crate) pin: bool,
    /// QEMU x86 machine type instead of `q35` (for example `pc`).
    pub(crate) machine: Option<String>,
    /// Extra devices: bhyve `-s` slot specifications (`5,nvme,ram=64`) or
    /// QEMU `-device`/`-drive` argument pairs, passed through as given.
    pub(crate) devices: Vec<String>,
    /// The USB and input set ([`USB_SLOT`] on bhyve, [`Vm::usb_args`] on
    /// QEMU).
    pub(crate) usb: bool,
    /// QEMU: a named CPU model (`IvyBridge-v2`) instead of the host's
    /// (KVM) or `max` (TCG), to boot on an older processor's feature set.
    pub(crate) cpu: Option<&'static str>,
    /// QEMU: the SMBIOS system structure (type 1) in place of the test
    /// machine's, with the test devices (`-smbios type=1,...` syntax).
    pub(crate) smbios_system: Option<&'static str>,
    /// QEMU: a QMP socket at this path, to type and read the screen
    /// through ([`crate::qmp`]).
    pub(crate) qmp: Option<PathBuf>,
    /// A virtio-net interface, `vtnet0` (docs/NETWORKING.md §15); none
    /// without.
    pub(crate) net: Option<Net>,
    /// bhyve: told apart from this process's other machines by this
    /// suffix to its name.
    pub(crate) instance: &'static str,
}

/// QEMU's Intel HD Audio controller (docs/AUDIO.md section 7.2): with a duplex codec on a back end
/// that takes what is played and gives silence for what is recorded (`wav` is `None`), or with an
/// output-only codec on a back end that writes what is played to a WAV file at 48 kHz, 16 bits,
/// stereo (the file back end has no input).
pub(crate) fn audio_devices(wav: Option<&Path>) -> Vec<String> {
    let (backend, codec) = match wav {
        Some(p) => (
            format!(
                "wav,id=snd0,path={},out.frequency=48000,out.channels=2,out.format=s16",
                p.display()
            ),
            "hda-output,audiodev=snd0",
        ),
        None => ("none,id=snd0".into(), "hda-duplex,audiodev=snd0"),
    };
    vec![
        "-audiodev".into(),
        backend,
        "-device".into(),
        "ich9-intel-hda".into(),
        "-device".into(),
        codec.into(),
    ]
}

/// The network a machine's virtio-net interface is on.
#[derive(Debug)]
pub(crate) enum Net {
    /// QEMU's user-mode network: DHCPv4 (the guest is 10.0.2.15, the
    /// router 10.0.2.2), router advertisements for `fec0::/64` (the
    /// router `fe80::2`), DNS at 10.0.2.3, and outbound NAT. Each pair
    /// forwards a TCP port on the host's loopback to one on the guest.
    User { forwards: Vec<(u16, u16)> },
    /// bhyve: a tap on the build server's test bridge
    /// (tools/netlab/setup-server.sh), which serves DHCPv4 in
    /// 10.77.0.0/24, router advertisements for `fd77:77:77::/64`, DNS,
    /// and outbound NAT.
    Bridge(Tap),
}

/// A tap on the test bridge, `abyssnet0`, destroyed when dropped.
#[derive(Debug)]
pub(crate) struct Tap(String);

impl Tap {
    /// The test bridge.
    pub(crate) const BRIDGE: &str = "abyssnet0";

    /// A new tap, a member of [`Tap::BRIDGE`].
    pub(crate) fn new() -> Result<Self> {
        let name = crate::perf::doas(&["ifconfig", "tap", "create"])?
            .trim()
            .to_owned();
        let tap = Self(name);
        crate::perf::doas(&["ifconfig", Self::BRIDGE, "addm", &tap.0])?;
        crate::perf::doas(&["ifconfig", &tap.0, "up"])?;
        Ok(tap)
    }

    pub(crate) fn name(&self) -> &str {
        &self.0
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        let _ = crate::perf::doas(&["ifconfig", &self.0, "destroy"]);
    }
}

/// bhyve's xHCI slot: its only USB device is a tablet.
pub(crate) const USB_SLOT: &str = "30,xhci,tablet";

/// The size of each USB scratch disk.
const USB_DISK_SIZE: u64 = 32 << 20;
/// The Bulk-Only one's: room for a FAT32 stick (`newfs_msdos` wants 65525
/// clusters), which the MBR test writes there.
const USB_BBB_DISK_SIZE: u64 = 64 << 20;

/// Host CPUs per physical core on the build server (P-cores have SMT).
pub(crate) const PIN_STRIDE: u32 = 2;

/// A captured run: the verdict and QEMU's exit status, if it exited by
/// itself.
#[derive(Debug)]
pub(crate) struct Captured {
    pub(crate) outcome: Outcome,
    pub(crate) exit_code: Option<i32>,
}

/// How a captured run ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The image printed the pass marker.
    Passed,
    /// The image printed the fail marker or exited without passing.
    Failed(String),
    /// No verdict before the deadline.
    TimedOut,
}

pub(crate) fn cmd_run(mut args: Args) -> Result<()> {
    let arch = Arch::one_from_args(&mut args)?;
    let opts = build::Options::from_args(&mut args);
    let smp = args
        .take_value("--smp")?
        .map_or(Ok(4), |s| s.parse())
        .map_err(|_| "bad --smp")?;
    let mem = args.take_value("--mem")?.unwrap_or_else(|| "2G".into());
    let gdb = args.take_flag("--gdb");
    let display = args.take_flag("--display");
    let el2 = args.take_flag("--el2");
    let iommu = args.take_flag("--iommu");
    let usb = args.take_flag("--usb");
    // An HD Audio controller and codec, to a WAV file (`--audio FILE`) or to nothing (`--audio none`).
    let audio = args.take_value("--audio")?;
    // A second display, driven by the `vtgpu` driver.
    let virtio_gpu = args.take_flag("--virtio-gpu");
    let no_vga = args.take_flag("--no-vga");
    let venus = args.take_flag("--venus");
    let qmp = args.take_value("--qmp")?;
    // An image made elsewhere (an installed root from the build
    // server), and the guest's network: `--forward HOST:GUEST` forwards
    // a port of the host's loopback to one of the guest's.
    let disk_arg = args.take_value("--disk")?;
    // A second disk, raw, after the first (swap tests, scratch space).
    let extra_disk = args.take_value("--extra-disk")?.map(PathBuf::from);
    let mut forwards = Vec::new();
    while let Some(f) = args.take_value("--forward")? {
        let (h, g) = f.split_once(':').ok_or("--forward wants HOST:GUEST")?;
        forwards.push((
            h.parse().map_err(|_| "bad --forward host port")?,
            g.parse().map_err(|_| "bad --forward guest port")?,
        ));
    }
    let net = args.take_flag("--net") || !forwards.is_empty();
    let vmm = Vmm::parse(&args.take_value("--vmm")?.unwrap_or_else(|| "qemu".into()))?;
    if !vmm.available(arch) {
        return Err(format!("{vmm:?} cannot run {arch} guests on this host").into());
    }
    // A fixed kernel address makes debugger sessions repeatable.
    let default_cmdline = if gdb { "kaslr=0" } else { "" };
    let cmdline = args
        .take_value("--cmdline")?
        .unwrap_or_else(|| default_cmdline.into());
    args.finish()?;

    let disk = match disk_arg {
        Some(p) => PathBuf::from(p),
        None => image::build(arch, opts, &cmdline)?,
    };
    // bhyve has no user-mode network: its guest joins the build server's
    // test bridge (docs/NETWORKING.md §15), by DHCP, and is reached there.
    let net = match (net, vmm) {
        (false, _) => None,
        (true, Vmm::Qemu) => Some(Net::User { forwards }),
        (true, Vmm::Bhyve) if forwards.is_empty() => Some(Net::Bridge(Tap::new()?)),
        (true, Vmm::Bhyve) => return Err("--forward is QEMU's: bhyve guests are bridged".into()),
    };
    let vm = Vm {
        net,
        smp,
        mem,
        gdb,
        display,
        el2,
        iommu,
        usb,
        devices: audio
            .map(|a| audio_devices((a != "none").then(|| Path::new(&a))))
            .unwrap_or_default(),
        qmp: qmp.as_ref().map(PathBuf::from),
        extra_disk,
        ..Vm::new(vmm, arch, disk)
    };
    let mut vm = vm;
    vm.no_vga = no_vga || venus;
    vm.venus = venus;
    if virtio_gpu {
        vm.devices
            .extend(["-device".into(), "virtio-gpu-pci".into()]);
    }

    let mut cmd = vm.command()?;
    if vmm == Vmm::Qemu {
        vm.serial(&mut cmd, "mon:stdio");
    } else if qmp.is_some() {
        return Err("--qmp needs QEMU".into());
    }
    if gdb {
        let kernel = build::kernel_path(arch, opts);
        let gdb = match arch {
            Arch::X86_64 => "gdb",
            Arch::Aarch64 => "gdb-multiarch (or gdb with aarch64 support)",
        };
        eprintln!("xtask: QEMU is waiting for a debugger on localhost:1234; the kernel is unslid");
        eprintln!(
            "xtask:   {gdb} {} -ex 'target remote localhost:1234'",
            kernel.display()
        );
    }
    match vmm {
        Vmm::Qemu => eprintln!("xtask: starting QEMU ({arch}); Ctrl-A X quits"),
        Vmm::Bhyve => eprintln!("xtask: starting bhyve ({arch}); the guest powering off ends it"),
    }
    let result = util::run(&mut cmd);
    vm.cleanup();
    // bhyve exits 1 when the guest powers off, which is success here.
    match (vmm, result) {
        (Vmm::Bhyve, Err(e)) if e.to_string().contains("exit status: 1") => Ok(()),
        (_, r) => r,
    }
}

fn find(env: &str, candidates: &[&str]) -> Result<PathBuf> {
    if let Some(p) = std::env::var_os(env) {
        return Ok(PathBuf::from(p));
    }
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .ok_or_else(|| format!("no UEFI firmware found; install edk2 or set {env}").into())
}

/// Whether hardware virtualization is usable for `arch` on this host.
fn kvm_available(arch: Arch) -> bool {
    let native = matches!(
        (arch, std::env::consts::ARCH),
        (Arch::X86_64, "x86_64") | (Arch::Aarch64, "aarch64")
    );
    native
        && cfg!(target_os = "linux")
        && fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok()
}

impl Vm {
    /// A machine with the defaults: 4 CPUs, 1 GiB, no test devices.
    pub(crate) fn new(vmm: Vmm, arch: Arch, disk: PathBuf) -> Self {
        Self {
            vmm,
            arch,
            disk,
            nvme: false,
            no_vga: false,
            venus: false,
            smp: 4,
            mem: "1G".into(),
            gdb: false,
            display: false,
            el2: false,
            iommu: false,
            test_devices: false,
            allow_reset: false,
            extra_disk: None,
            pin: false,
            machine: None,
            devices: Vec::new(),
            usb: false,
            cpu: None,
            smbios_system: None,
            qmp: None,
            net: None,
            instance: "",
        }
    }

    /// QEMU's serial ports: the console on `backend`, then on x86 a second
    /// COM port connected to nothing, a terminal of its own (`ttyu1`).
    /// Made after the console's, so the machine lists it second.
    pub(crate) fn serial(&self, cmd: &mut Command, backend: &str) {
        cmd.args(["-serial", backend]);
        if self.arch == Arch::X86_64 {
            cmd.args([
                "-chardev",
                "null,id=com2",
                "-device",
                "isa-serial,chardev=com2,index=1",
            ]);
        }
    }

    /// The hypervisor command line. For QEMU, without a serial backend.
    pub(crate) fn command(&self) -> Result<Command> {
        match self.vmm {
            Vmm::Qemu => self.qemu_command(),
            Vmm::Bhyve => self.bhyve_command(),
        }
    }

    /// The bhyve instance name: unique per xtask process and
    /// [`Vm::instance`].
    fn bhyve_name(&self) -> String {
        format!("abyss-{}{}", std::process::id(), self.instance)
    }

    fn bhyve_command(&self) -> Result<Command> {
        if !self.vmm.available(self.arch) {
            return Err("bhyve runs amd64 guests on FreeBSD hosts only".into());
        }
        let vars = self.disk.with_extension("bhyve-vars.fd");
        fs::copy(BHYVE_VARS, &vars)
            .map_err(|e| format!("{BHYVE_VARS}: {e} (pkg install edk2-bhyve)"))?;
        // A stale instance with our name would make bhyve refuse to start.
        self.cleanup();
        destroy_dead_instances();
        let status = Command::new("doas").args(["kldload", "-n", "vmm"]).status();
        if !status.is_ok_and(|s| s.success()) {
            return Err("cannot load vmm.ko (doas kldload vmm)".into());
        }
        let mut c = Command::new("doas");
        c.arg("bhyve");
        c.arg("-c").arg(self.smp.to_string());
        c.arg("-m").arg(&self.mem);
        // Yield on HLT, tolerate unimplemented MSRs, destroy on power-off,
        // and keep the RTC in UTC (what FreeBSD assumes without
        // /etc/wall_cmos_clock).
        c.args(["-H", "-w", "-D", "-u"]);
        c.args(["-s", "0,hostbridge", "-s", "31,lpc", "-l", "com1,stdio"]);
        c.arg("-l")
            .arg(format!("bootrom,{BHYVE_CODE},{}", vars.display()));
        let model = if self.nvme { "nvme" } else { "virtio-blk" };
        c.arg("-s")
            .arg(format!("2,{model},{}", self.disk.display()));
        c.args(["-s", "3,virtio-rnd"]);
        if let Some(d) = &self.extra_disk {
            c.arg("-s").arg(format!("4,virtio-blk,{}", d.display()));
        }
        for d in &self.devices {
            c.arg("-s").arg(d);
        }
        if self.usb {
            c.arg("-s").arg(USB_SLOT);
        }
        match &self.net {
            None => {}
            Some(Net::User { .. }) => {
                // Its guests join the build server's test bridge instead
                // (docs/NETWORKING.md §15).
                return Err("bhyve has no user-mode network".into());
            }
            Some(Net::Bridge(tap)) => {
                c.arg("-s").arg(format!("5,virtio-net,{}", tap.name()));
            }
        }
        if self.pin {
            for v in 0..self.smp {
                c.arg("-p").arg(format!("{v}:{}", v * PIN_STRIDE));
            }
        }
        // A framebuffer so the guest gets a GOP; VNC on a port per process
        // (and per instance: another 2000 up for a second machine).
        let second = if self.instance.is_empty() { 0 } else { 2000 };
        let port = 5900 + std::process::id() % 1000 + second;
        c.arg("-s")
            .arg(format!("29,fbuf,tcp=127.0.0.1:{port},w=1024,h=768"));
        c.arg(self.bhyve_name());
        Ok(c)
    }

    /// Releases hypervisor state a run may leave behind.
    pub(crate) fn cleanup(&self) {
        if self.vmm == Vmm::Bhyve {
            let _ = Command::new("doas")
                .args(["bhyvectl", "--destroy"])
                .arg(format!("--vm={}", self.bhyve_name()))
                .stderr(Stdio::null())
                .status();
        }
    }

    /// Raises an NMI on every vCPU (bhyve only), for the kernel's
    /// backtraces of a hung guest; false if it could not.
    pub(crate) fn nmi(&self) -> bool {
        self.vmm == Vmm::Bhyve
            && (0..self.smp).all(|cpu| {
                Command::new("doas")
                    .args(["bhyvectl", "--inject-nmi"])
                    .arg(format!("--vm={}", self.bhyve_name()))
                    .arg(format!("--cpu={cpu}"))
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            })
    }

    fn qemu_command(&self) -> Result<Command> {
        let (bin, code, vars) = match self.arch {
            Arch::X86_64 => (
                "qemu-system-x86_64",
                find("ABYSS_FW_CODE", X86_64_CODE)?,
                find("ABYSS_FW_VARS", X86_64_VARS)?,
            ),
            Arch::Aarch64 => (
                "qemu-system-aarch64",
                find("ABYSS_FW_CODE", AARCH64_CODE)?,
                find("ABYSS_FW_VARS", AARCH64_VARS)?,
            ),
        };
        // Firmware writes its variable store, so each run gets a fresh copy.
        let vars_copy = self.disk.with_extension("vars.fd");
        fs::copy(&vars, &vars_copy).map_err(|e| format!("{}: {e}", vars.display()))?;

        let mut c = Command::new(bin);
        match self.arch {
            Arch::X86_64 if self.iommu => return Err("--iommu is aarch64's (SMMUv3)".into()),
            Arch::X86_64 => c.args(["-machine", self.machine.as_deref().unwrap_or("q35")]),
            Arch::Aarch64 => {
                let mut m = String::from("virt,gic-version=3,acpi=on");
                if self.el2 {
                    m.push_str(",virtualization=on");
                }
                if self.iommu {
                    m.push_str(",iommu=smmuv3");
                }
                c.arg("-machine").arg(m)
            }
        };
        // Behind the SMMU, a virtio device must say it honours the
        // platform's DMA translation; without it QEMU's bypass the vIOMMU.
        // Only a modern (non-transitional) device may offer that.
        let pci = |d: &str| -> String {
            if self.iommu && d.starts_with("virtio-") && d.contains("-pci") {
                format!("{d},disable-legacy=on,iommu_platform=on")
            } else {
                d.to_owned()
            }
        };
        if self.test_devices {
            match self.arch {
                Arch::X86_64 => c.args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]),
                Arch::Aarch64 => c.args(["-semihosting-config", "enable=on,target=native"]),
            };
            // Known SMBIOS strings, which the loader must put in the kernel
            // environment as FreeBSD's does (`smbios.*`; kernel/src/kenv.rs's
            // test).
            for (i, arg) in SMBIOS_ARGS.iter().enumerate() {
                match self.smbios_system {
                    Some(t1) if arg.starts_with("type=1,") && i > 0 => c.arg(t1),
                    _ => c.arg(arg),
                };
            }
        }
        // EL2 for the guest needs TCG (KVM would need nested virtualization).
        let accel = if kvm_available(self.arch) && !self.el2 {
            "kvm"
        } else {
            "tcg"
        };
        let cpu = self
            .cpu
            .unwrap_or(if accel == "kvm" { "host" } else { "max" });
        c.args(["-accel", accel, "-cpu", cpu]);
        c.arg("-smp").arg(self.smp.to_string());
        c.arg("-m").arg(&self.mem);
        if self.venus {
            // Blob resources are host-visible memory of the guest's.
            c.arg("-object").arg(format!(
                "memory-backend-memfd,id=mem1,size={},share=on",
                self.mem
            ));
            c.args(["-machine", "memory-backend=mem1"]);
            // The host's Vulkan drivers Venus may use: the open drivers
            // only, unless the environment says otherwise (the proprietary
            // NVIDIA driver cannot give the guest mappable memory).
            if std::env::var_os("VK_DRIVER_FILES").is_none() {
                let icd = "/usr/share/vulkan/icd.d/radeon_icd.x86_64.json";
                if std::path::Path::new(icd).exists() {
                    c.env("VK_DRIVER_FILES", icd);
                }
            }
        }
        c.arg("-drive").arg(pflash(0, &code, true));
        c.arg("-drive").arg(pflash(1, &vars_copy, false));
        if self.arch == Arch::X86_64 {
            // The default VGA, in the slot it would take (before the
            // disks), with an id that input devices can be bound to.
            c.args(["-vga", "none"]);
            if !self.no_vga {
                c.args(["-device", "VGA,id=video0"]);
            }
        }
        if self.venus {
            // After the VGA card, so the firmware's framebuffer is the VGA's
            // when there is one (the card with the host's Vulkan behind it
            // has none).
            c.args([
                "-device",
                "virtio-gpu-gl-pci,id=gpu0,venus=on,blob=on,hostmem=512M",
            ]);
        }
        c.arg("-drive").arg(format!(
            "if=none,id=disk0,format=raw,file={}",
            self.disk.display()
        ));
        if self.nvme {
            c.args(["-device", "nvme,serial=abyssboot,drive=disk0,bootindex=0"]);
        } else {
            c.arg("-device")
                .arg(pci("virtio-blk-pci,drive=disk0,bootindex=0"));
        }
        if let Some(d) = &self.extra_disk {
            c.arg("-drive")
                .arg(format!("if=none,id=disk1,format=raw,file={}", d.display()));
            c.arg("-device").arg(pci("virtio-blk-pci,drive=disk1"));
        }
        // Gives firmware an EFI_RNG_PROTOCOL, the loader's KASLR source.
        // It sits behind a PCIe root port so a PCI-PCI bridge, and
        // interrupts through one, are always under test.
        // (Conventional PCI machines such as `pc` have no root ports.)
        if self.machine.is_none() {
            c.args(["-device", "pcie-root-port,id=rp0,chassis=1,slot=1"]);
            c.arg("-device").arg(pci("virtio-rng-pci,bus=rp0"));
        } else {
            c.arg("-device").arg(pci("virtio-rng-pci"));
        }
        if self.arch == Arch::Aarch64 {
            // `virt` has no display; ramfb gives edk2 a linear-framebuffer
            // GOP (virtio-gpu's GOP is blit-only).
            c.args(["-device", "ramfb,id=video0"]);
        }
        c.args(self.devices.iter().map(|d| pci(d)));
        if self.usb {
            c.args(self.usb_args()?.iter().map(|d| pci(d)));
        }
        match &self.net {
            None => {
                c.args(["-nic", "none"]);
            }
            Some(Net::User { forwards }) => {
                // Both named: naming only one turns the other off.
                let mut netdev = String::from("user,id=net0,ipv4=on,ipv6=on");
                for (host, guest) in forwards {
                    netdev.push_str(&format!(",hostfwd=tcp:127.0.0.1:{host}-:{guest}"));
                }
                c.arg("-netdev").arg(netdev);
                c.arg("-device").arg(pci("virtio-net-pci,netdev=net0"));
            }
            Some(Net::Bridge(_)) => return Err("the test bridge is bhyve's".into()),
        }
        if let Some(sock) = &self.qmp {
            let _ = fs::remove_file(sock);
            c.arg("-qmp")
                .arg(format!("unix:{},server=on,wait=off", sock.display()));
        }
        if !self.allow_reset {
            c.arg("-no-reboot");
        }
        // Debugging aid: more QEMU arguments, split at spaces (`-trace ...`).
        if let Some(extra) = std::env::var_os("ABYSS_QEMU_EXTRA") {
            c.args(extra.to_string_lossy().split_whitespace());
        }
        if let Some(d) = std::env::var_os("ABYSS_QEMU_DISPLAY") {
            // Any QEMU display (`egl-headless` for the 3D tests).
            c.arg("-display").arg(d);
        } else if let Some(vnc) = std::env::var_os("ABYSS_QEMU_VNC") {
            // A remote display, for tests that resize it (`127.0.0.1:77`).
            let mut spec = std::ffi::OsString::from("vnc=");
            spec.push(vnc);
            c.arg("-display").arg(spec);
        } else if self.venus {
            c.args(["-display", "egl-headless"]);
        } else if !self.display {
            c.args(["-display", "none"]);
        }
        if self.gdb {
            c.args(["-s", "-S"]);
        } else if std::env::var_os("ABYSS_QEMU_GDB").is_some() {
            // A stub to attach to a hung test run (not waiting at start).
            c.arg("-s");
        }
        Ok(c)
    }

    /// The USB and input devices: an xHCI with a keyboard, a tablet, a hub
    /// with a mouse behind it, a Bulk-Only disk and a UAS disk (blank
    /// scratch images beside the boot disk), and virtio keyboard and
    /// tablet.
    ///
    /// The virtio devices are bound to the display (`video0`), so QEMU
    /// sends them only input addressed to it (`xtask qmp --device
    /// video0`), and everything else to the USB ones.
    ///
    /// Ports are fixed so names and locations stay stable. Each of the
    /// xHCI's first eight ports takes either speed, the ninth only USB 2:
    /// the keyboard and tablet run at high speed, the hub (QEMU's is USB
    /// 1.1) and its mouse at full speed, the Bulk-Only disk and the first
    /// UAS one (two LUNs, on streams) at SuperSpeed, and the second UAS
    /// one at high speed (without streams).
    fn usb_args(&self) -> Result<Vec<String>> {
        let scratch = |what: &str| -> Result<PathBuf> {
            let p = self.disk.with_extension(format!("usb-{what}.img"));
            let size = if what == "bbb" {
                USB_BBB_DISK_SIZE
            } else {
                USB_DISK_SIZE
            };
            fs::File::create(&p)?.set_len(size)?;
            Ok(p)
        };
        let drive = |what: &str| -> Result<String> {
            Ok(format!(
                "if=none,id=usb{what},format=raw,file={}",
                scratch(what)?.display()
            ))
        };
        let (bbb, uas, uas_lun1, uas2) = (
            drive("bbb")?,
            drive("uas")?,
            drive("uaslun1")?,
            drive("uas2")?,
        );
        let args = [
            "-device",
            "qemu-xhci,id=xhci,p2=9,p3=8",
            "-device",
            "usb-kbd,bus=xhci.0,port=1",
            "-device",
            "usb-tablet,bus=xhci.0,port=2",
            "-device",
            "usb-hub,bus=xhci.0,port=3",
            "-device",
            "usb-mouse,bus=xhci.0,port=3.1",
            "-drive",
            &bbb,
            "-device",
            "usb-storage,id=bbb0,bus=xhci.0,port=4,drive=usbbbb,serial=abyssbbb",
            "-device",
            "usb-uas,id=uas0,bus=xhci.0,port=5",
            "-drive",
            &uas,
            "-device",
            "scsi-hd,bus=uas0.0,scsi-id=0,lun=0,drive=usbuas,serial=abyssuas",
            "-drive",
            &uas_lun1,
            "-device",
            "scsi-hd,bus=uas0.0,scsi-id=0,lun=1,drive=usbuaslun1,serial=abyssuaslun1",
            "-device",
            "usb-uas,id=uas1,bus=xhci.0,port=9",
            "-drive",
            &uas2,
            "-device",
            "scsi-hd,bus=uas1.0,scsi-id=0,lun=0,drive=usbuas2,serial=abyssuas2",
            "-device",
            "virtio-keyboard-pci,id=vkbd,display=video0",
            "-device",
            "virtio-tablet-pci,id=vtablet,display=video0",
        ];
        Ok(args.iter().map(|&a| a.to_owned()).collect())
    }

    /// Runs headless with the serial console captured to `log`, until the
    /// image reports a ktest verdict, exits, or `timeout` passes.
    pub(crate) fn run_captured(
        &self,
        timeout: Duration,
        log: &Path,
        echo: bool,
    ) -> Result<Captured> {
        self.run_until(timeout, log, echo, &ktest_verdict)
    }

    /// As [`Self::run_captured`], with `verdict` judging each console line.
    pub(crate) fn run_until(
        &self,
        timeout: Duration,
        log: &Path,
        echo: bool,
        verdict_of: &dyn Fn(&str) -> Option<Outcome>,
    ) -> Result<Captured> {
        let mut cmd = self.command()?;
        // A QMP socket, for tests that press the power button.
        let qmp = (self.vmm == Vmm::Qemu && self.test_devices).then(|| {
            let mut sock = log.with_extension("qmp");
            // A UNIX socket's path must fit `sun_path` (104 bytes); a
            // deep checkout (a worktree) puts it in the temporary
            // directory instead.
            if sock.as_os_str().len() >= 100 {
                let name = log
                    .file_stem()
                    .map_or_else(|| "qemu".into(), |s| s.to_string_lossy().into_owned());
                sock =
                    std::env::temp_dir().join(format!("abyss-{}-{name}.qmp", std::process::id()));
            }
            let _ = fs::remove_file(&sock);
            sock
        });
        if self.vmm == Vmm::Qemu {
            self.serial(&mut cmd, "stdio");
            cmd.args(["-monitor", "none"]);
        }
        if let Some(sock) = &qmp {
            cmd.arg("-qmp")
                .arg(format!("unix:{},server=on,wait=off", sock.display()));
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().map_err(|e| format!("cannot start QEMU: {e}"))?;
        let stdout = child.stdout.take().ok_or("QEMU stdout not captured")?;

        let (tx, rx) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                let Ok(line) = line else { break };
                if tx
                    .send(String::from_utf8_lossy(&line).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut logfile = fs::File::create(log)?;
        let deadline = Instant::now() + timeout;
        let mut verdict = None;
        while verdict.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(line) => {
                    let line = strip_ansi(&line);
                    writeln!(logfile, "{line}")?;
                    if echo {
                        println!("  | {line}");
                    }
                    verdict = verdict_of(&line);
                    if let Some(sock) = qmp
                        .as_ref()
                        .filter(|_| line.contains(ktest::POWER_BUTTON_MARKER))
                        && let Err(e) = press_power_button(sock)
                    {
                        println!("  (could not press the power button: {e})");
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => verdict = Some(Outcome::TimedOut),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    verdict = Some(Outcome::Failed("QEMU exited without a verdict".into()));
                }
            }
        }
        // A hang: record where every CPU is, for symbolizing.
        if matches!(verdict, Some(Outcome::TimedOut))
            && let Some(sock) = &qmp
        {
            // Paused, so the registers and the frames agree.
            let _ = qmp_command(sock, "stop");
            match qmp_command(sock, "info registers -a") {
                Ok(regs) => {
                    writeln!(logfile, "xtask: timed out; CPU registers:")?;
                    writeln!(logfile, "{regs}")?;
                    for (cpu, pc, fp) in frames_of(&regs) {
                        let walk = backtrace(sock, cpu, fp);
                        let walk: Vec<String> = walk.iter().map(|a| format!("{a:#x}")).collect();
                        writeln!(
                            logfile,
                            "xtask: CPU#{cpu} at {pc:#x}, returns to {}",
                            walk.join(" ")
                        )?;
                    }
                }
                Err(e) => writeln!(logfile, "xtask: timed out; no registers ({e})")?,
            }
        }
        // bhyve has no monitor: an NMI has the kernel print where each CPU
        // is, which the wait below logs.
        if matches!(verdict, Some(Outcome::TimedOut)) && self.nmi() {
            writeln!(logfile, "xtask: timed out; NMI sent to every CPU")?;
        }
        // Give the image a moment to power off by itself, then make sure;
        // what it prints meanwhile (how it powered off) is logged too.
        let grace = Instant::now() + Duration::from_secs(5);
        while Instant::now() < grace && child.try_wait()?.is_none() {
            if let Ok(line) = rx.recv_timeout(Duration::from_millis(50)) {
                let line = strip_ansi(&line);
                writeln!(logfile, "{line}")?;
                if echo {
                    println!("  | {line}");
                }
            }
        }
        // And whatever was still in flight when it exited.
        while let Ok(line) = rx.recv_timeout(Duration::from_millis(100)) {
            writeln!(logfile, "{}", strip_ansi(&line))?;
        }
        let exit_code = match child.try_wait()? {
            Some(status) => status.code(),
            None => {
                // Under doas, killing the child would leave bhyve running.
                self.cleanup();
                let _ = child.kill();
                let _ = child.wait();
                None
            }
        };
        self.cleanup();
        let _ = reader.join();
        Ok(Captured {
            outcome: verdict.unwrap_or(Outcome::TimedOut),
            exit_code,
        })
    }
}

/// The process that named the bhyve instance `name`, if the name is one of
/// [`Vm::bhyve_name`]'s.
fn instance_owner(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("abyss-")?;
    let pid = rest.strip_suffix("-peer").unwrap_or(rest);
    (!pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit())).then_some(pid)
}

/// Destroys the bhyve instances of runs that were killed before
/// [`Vm::cleanup`], which go on holding their guests' memory: those whose
/// xtask is gone and that no `bhyve` runs.
fn destroy_dead_instances() {
    let Ok(dir) = fs::read_dir("/dev/vmm") else {
        return;
    };
    let found = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .stdout(Stdio::null())
            .status()
            // Not knowing is not a reason to destroy.
            .map_or(true, |s| s.code() != Some(1))
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(pid) = instance_owner(name) else {
            continue;
        };
        if found("ps", &["-p", pid]) || found("pgrep", &["-f", &format!("^bhyve: {name}( |$)")]) {
            continue;
        }
        let _ = Command::new("doas")
            .args(["bhyvectl", "--destroy"])
            .arg(format!("--vm={name}"))
            .stderr(Stdio::null())
            .status();
    }
}

/// Each CPU's number, program counter, and frame pointer, from `info
/// registers -a` (`RIP` and `RBP` on x86, `PC` and `X29` on Arm).
fn frames_of(regs: &str) -> Vec<(u32, u64, u64)> {
    let field = |block: &str, name: &str| {
        block
            .split_ascii_whitespace()
            .find_map(|w| w.strip_prefix(name)?.strip_prefix('='))
            .and_then(|v| u64::from_str_radix(v, 16).ok())
    };
    regs.split("CPU#")
        .skip(1)
        .filter_map(|block| {
            let cpu = block
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()?;
            let pc = field(block, "RIP").or_else(|| field(block, "PC"))?;
            let fp = field(block, "RBP").or_else(|| field(block, "X29"))?;
            Some((cpu, pc, fp))
        })
        .collect()
}

/// The return addresses up the kernel frame-pointer chain from `fp` on
/// `cpu`, read through the monitor: each frame holds the caller's frame
/// pointer, then the return address.
fn backtrace(sock: &Path, cpu: u32, mut fp: u64) -> Vec<u64> {
    const KERNEL: u64 = 0xffff_0000_0000_0000;
    let mut out = Vec::new();
    while fp >= KERNEL && fp.is_multiple_of(8) && out.len() < 32 {
        let Ok(text) = qmp_command_on(sock, &format!("x /2gx {fp:#x}"), Some(cpu)) else {
            break;
        };
        let words: Vec<u64> = text
            .split_once(':')
            .map(|(_, rest)| rest)
            .unwrap_or("")
            .split_ascii_whitespace()
            .filter_map(|w| u64::from_str_radix(w.strip_prefix("0x")?, 16).ok())
            .collect();
        let [next, ret, ..] = words[..] else {
            break;
        };
        if ret < KERNEL {
            break;
        }
        out.push(ret);
        if next <= fp {
            break;
        }
        fp = next;
    }
    out
}

/// Runs a human monitor command through the QMP socket; returns its
/// output.
fn qmp_command(sock: &Path, command: &str) -> Result<String> {
    qmp_command_on(sock, command, None)
}

/// As [`qmp_command`], with CPU `cpu` the monitor's current one.
fn qmp_command_on(sock: &Path, command: &str, cpu: Option<u32>) -> Result<String> {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = vec![0u8; 1 << 20];
    let _ = s.read(&mut buf)?;
    writeln!(s, r#"{{"execute":"qmp_capabilities"}}"#)?;
    let _ = s.read(&mut buf)?;
    writeln!(
        s,
        r#"{{"execute":"human-monitor-command","arguments":{{"command-line":"{command}"{}}}}}"#,
        cpu.map_or(String::new(), |c| format!(r#","cpu-index":{c}"#))
    )?;
    let mut out = Vec::new();
    // The reply can span reads; it ends with a newline after the JSON.
    loop {
        let n = s.read(&mut buf)?;
        out.extend_from_slice(&buf[..n]);
        if n == 0 || out.ends_with(b"\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&out);
    Ok(text.replace("\\r\\n", "\n").replace("\\n", "\n"))
}

/// Presses the VM's power button through its QMP socket.
fn press_power_button(sock: &Path) -> Result<()> {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = [0u8; 4096];
    // The greeting, then each command's reply.
    let _ = s.read(&mut buf)?;
    for cmd in [
        r#"{"execute":"qmp_capabilities"}"#,
        r#"{"execute":"system_powerdown"}"#,
    ] {
        writeln!(s, "{cmd}")?;
        let _ = s.read(&mut buf)?;
    }
    Ok(())
}

/// The ktest pass and fail markers.
fn ktest_verdict(line: &str) -> Option<Outcome> {
    if line.contains(ktest::PASS_MARKER) {
        Some(Outcome::Passed)
    } else if line.contains(ktest::FAIL_MARKER) {
        Some(Outcome::Failed("image reported failure".into()))
    } else {
        None
    }
}

fn pflash(unit: u32, path: &Path, readonly: bool) -> String {
    let ro = if readonly { ",readonly=on" } else { "" };
    format!(
        "if=pflash,format=raw,unit={unit}{ro},file={}",
        path.display()
    )
}

/// Removes ANSI escape sequences and carriage returns from firmware output.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    // Parameters end at the first letter.
                    for c in chars.by_ref() {
                        if c.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            }
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_instances_have_an_owner() {
        assert_eq!(instance_owner("abyss-10537"), Some("10537"));
        assert_eq!(instance_owner("abyss-10537-peer"), Some("10537"));
        for other in [
            "abyss-build-16",
            "abyss-",
            "abyss--peer",
            "guest-12",
            "abyss-12a",
        ] {
            assert_eq!(instance_owner(other), None, "{other}");
        }
    }

    #[test]
    fn frames_from_info_registers() {
        let regs = "{\"return\": \"\nCPU#0\nRAX=0000000000000001 RBX=0000000000000002\n\
            RSI=0000000000000010 RDI=ffff80003bf7c168 RBP=ffffc000100ffd40 RSP=ffffc000100ffd30\n\
            RIP=ffffffff86cc86f9 RFL=00000097\nCPU#1\nPC=ffff000040001234 X29=ffff000041000ff0\n";
        assert_eq!(
            frames_of(regs),
            [
                (0, 0xffff_ffff_86cc_86f9, 0xffff_c000_100f_fd40),
                (1, 0xffff_0000_4000_1234, 0xffff_0000_4100_0ff0)
            ]
        );
    }

    #[test]
    fn strips_escapes() {
        assert_eq!(
            strip_ansi("\u{1b}[0m\u{1b}[37;40mBdsDxe: ok\r"),
            "BdsDxe: ok"
        );
        assert_eq!(strip_ansi("plain"), "plain");
    }
}
