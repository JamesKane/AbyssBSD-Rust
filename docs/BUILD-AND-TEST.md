# Build, Run, and Test

## 1. Environments

| Role | Machine | Notes |
|---|---|---|
| Primary dev | Linux workstation (Fedora) | Rust 1.99 via rustup, `qemu-system-{x86_64,aarch64}`, edk2 firmware (`/usr/share/edk2/{ovmf,aarch64,riscv}`) |
| Build/test server | FreeBSD 15.1-RELEASE amd64, ssh alias `abyss-build` (currently 192.168.0.2; i7-12700KF, 20 threads, 128 GiB) | SSH key auth, `doas`. Provides `makefs`, `mkimg`, `newfs`, `fsck_ffs`, `kyua`, `bhyve`, real FreeBSD headers, and differential-testing reference |
| ARM64 reference board | Orange Pi 6 Plus (CIX P1), Ubuntu at `192.168.0.27`; FreeBSD 16-CURRENT on the same NVMe | Untouched until P6's exit; reimaged in P8 for AbyssBSD. Serial console on the 3.3 V debug header (UART2). Linux and FreeBSD there are the ground truth ([HARDWARE.md §4](HARDWARE.md#4-board-profile-orange-pi-6-plus-cix-p1--sky1)) |
| AMD64 reference machine | Ryzen 9 7900X / X870E AORUS ELITE WIFI7, Fedora 44 at `192.168.0.16` | AbyssBSD lives only on the **second NVMe** (own ESP, own boot entry, booted once via `efibootmgr -n`). No serial port, so logs come from the framebuffer and the persistent log the loader saves to the ESP ([HARDWARE.md §5](HARDWARE.md#5-board-profile-amd64-ryzen-9-7900x--x870e-aorus-elite-wifi7)) |

### Build server setup (one time)

On each workstation, add an ssh alias so tooling never hard-codes the address:

```
# ~/.ssh/config
Host abyss-build
    HostName 192.168.0.2
    User jkane
    ServerAliveInterval 30
```

On the server:

```sh
doas pkg install rustup-init qemu edk2-qemu-x64 edk2-bhyve git gmake rsync
rustup-init -y --default-toolchain none     # toolchain comes from rust-toolchain.toml
```

The pkg `rust` (1.98 as of writing) is behind the dev workstation, so we use rustup on both hosts
to get the identical pinned toolchain. For arm64 QEMU on the server, the AArch64 edk2 firmware
ships inside the `qemu` package (`/usr/local/share/qemu/edk2-aarch64-code.fd`).

For the networked bhyve cases (docs/NETWORKING.md §15), once, from a workstation:

```sh
ssh abyss-build 'doas sh -s' < tools/netlab/setup-server.sh
```

It makes `abyssnet0`, a bridge of the server's own (not `bridge0`, which joins the LAN), with
10.77.0.1/24 and fd77:77:77::1/64; IPv4 forwarding with `pf` NAT through `igc0`, so guests reach
the internet but not the LAN; dnsmasq on the bridge only (DHCPv4, DNS); and `rtadvd` advertising
fd77:77:77::/64, with IPv6 forwarding on but `pf` keeping IPv6 on the test link. Everything is in
`rc.conf`; `tools/netlab/teardown-server.sh` undoes it. Each networked guest gets a tap on the
bridge for its run.

## 2. Build orchestration: `cargo xtask`

`xtask` is a workspace crate (host `std`, no external crates). It is the single entry point.
Implemented so far:

```
cargo xtask build   --arch <x86_64|aarch64|all> [--release] [--ktest]   # loader + kernel
cargo xtask image   --arch <a> [--release] [--ktest] [--cmdline "..."] [--root md|installed]
                    # GPT disk, FAT32 ESP -> build/<arch>/; `installed` is the multi-user
                    # boot's UFS2 root (disk-installed.img; makefs, so with --remote)
cargo xtask run     --arch <a> [--release] [--ktest] [--cmdline "..."] [--smp N] [--mem SIZE]
                    [--gdb] [--display] [--el2] [--iommu] [--vmm qemu|bhyve]
                    [--disk IMAGE] [--net] [--forward HOST:GUEST]...   # a made image; QEMU's
                    # user-mode network, or bhyve's test bridge (no --forward)
cargo xtask test    [--tier unit|boot|stress|all] [--arch <a|all>] [--duration S] [--verbose]
cargo xtask check                                        # rustfmt, clippy (host, loader, kernel), policy
cargo xtask policy                                       # path-only dependencies, SPDX headers
cargo xtask syscallgen [--check] [--src DIR]             # regenerate lib/base/abi syscall tables (15.1)
cargo xtask abi-check  [--arch <a|all>]                  # layouts vs FreeBSD headers, on the build server
cargo xtask unsafe-report                                # unsafe sites per crate
cargo xtask unsafe-review [--record PATH,..|all --commit C --by WHO]   # unsafe code changed since its review (UNSAFE-REVIEW.md)
cargo xtask --remote <command> ...                       # run any command on the build server
```

The ESP holds the loader at the removable-media path (`EFI/BOOT/BOOTX64.EFI`,
`EFI/BOOT/BOOTAA64.EFI`), the kernel at `EFI/ABYSS/KERNEL`, and the kernel command line at
`EFI/ABYSS/CMDLINE`. Names are 8.3 until `lib/fs/fat` writes long names. `--el2` starts aarch64
firmware at EL2 (`virtualization=on`, TCG only), so the kernel takes its EL2 exit path.
`--iommu` puts an SMMUv3 in front of aarch64's PCIe root complex (`iommu=smmuv3`) and every
virtio device behind it (`iommu_platform=on`; [IOMMU.md](IOMMU.md) §6).
`--vmm bhyve` runs amd64 under bhyve and needs a FreeBSD host (use `--remote`).

Kernel command-line words understood so far:

| Word | Effect |
|---|---|
| `kaslr=0` | The loader uses slide 0 (the default with `run --gdb`) |
| `abyss.halt=1` | Halt at the end instead of powering off, so the framebuffer stays visible |
| `abyss.qemu_exit=1` | Test kernels report their verdict as QEMU's exit status (set by `xtask test`) |
| `abyss.test.warm_reset=1` | Test kernels warm-reset once to exercise the persistent log ring |
| `abyss.test.orderly_reset=1` | With `warm_reset`, the first boot shuts its devices down before resetting |
| `abyss.test.skip=P[,P]` | Test kernels leave out the tests whose names start with any `P` |
| `abyss.test.only=P[,P]` | Test kernels run only the tests whose names start with any `P` (and are not skipped) |
| `abyss.stress=S` | Run the Phase 2 stress test for S seconds, then report and power off |
| `abyss.test.gpart.dump=1` | The `gpart` test prints the vnode disk it leaves (`gpart-dump: SECTOR HEX`, nonzero sectors), for FreeBSD's `gpart` and `fsck_ffs` to read on the build server |

`--tier stress` runs the Phase 2 stress test on both architectures with 8 CPUs and 2 GiB,
for `--duration` seconds (default 600). It uses 64 threads doing lock ping-pong, ordered
locking, sx locking, allocator churn, and timed sleeps. It passes when every thread made
progress, the witness saw no violations, and heap, page, and kernel-stack accounting balance.
The tier is not part of `all`. Boot tests run with 4 CPUs.

Setting `ABYSS_QEMU_GDB=1` gives test VMs a gdb stub on `localhost:1234` without waiting
at start, so you can attach to a hung run. Test images use KASLR, so subtract the slide the
loader prints before symbolizing addresses.

Performance comparison against FreeBSD (on the build server; PERFORMANCE.md §6):

```
cargo xtask --remote perf [--suite p2|p3|p4|p5|p6|p7|vt|diag] [--runs N] [--prepare]
                          [--freebsd-only | --abyss-only [--prof [--prof-cpu N]]]
cargo xtask --remote fetch-base [--arch <a|all>]   # base.txz, SHA-256 pinned: /rescue image, sysroot
cargo xtask --remote freebsd-shell                 # the boot-to-shell script against FreeBSD
cargo xtask --remote freebsd-multiuser             # the multi-user login script against FreeBSD
cargo xtask --remote freebsd-net [--vmm qemu|bhyve]  # the network script against FreeBSD
cargo xtask --remote netdiff [--freebsd] [--scenario NAME,...]  # packet captures vs FreeBSD's
cargo xtask --remote freebsd-usertests             # tests/user on FreeBSD 15.1 itself, either arch
cargo xtask --remote kyua-baseline [--resume] [--only DIR,...]  # FreeBSD's kyua results, per test case, in bhyve
cargo xtask --remote kyua [--resume] [--only DIR,...]  # AbyssBSD's, compared with them
cargo xtask kyua-board --dir DIR --name NAME [--freebsd] [--out FILE]  # a board run's results
cargo xtask kyua-compare --results FILE [--board]  # a results file held to its baseline again (triage)
```

`--freebsd-only` records FreeBSD's numbers alone, for a suite AbyssBSD cannot run yet (`p4`
until P4.7). `--abyss-only` runs AbyssBSD alone, for investigating; with `--prof` it boots with
`abyss.prof`, the kernel's sampling profiler (`kernel/src/prof.rs`), and prints its report for
each benchmark: the functions sampled most (every CPU every 100 µs), the hottest with their
callers, and the time spent waiting for the disk, by the waiter's call chain, with each CPU's
busy samples. `--prof-cpu N` (`abyss.prof.cpu=N`) lists the functions of CPU N's samples only:
`ubench` binds itself to CPU 1, so `--prof-cpu 1` leaves out what other threads do meanwhile. The multi-user suites (`p6`, `p7`) take `--prof` too: the
installed root boots with `abyss.prof`, and each result line on its console ends a report. Under
the profiler `ubench` runs each create/rename/unlink storm phase 30 rounds with only that phase
sampled (`kprof pause` and `kprof resume` lines). `fetch-base` keeps each architecture's `base.txz` under
`~/abyss/dist/15.1-RELEASE/<arch>/`: the archive, `root/` (`/rescue`, `/lib`, `/usr/include`,
`/usr/lib`; a sysroot for static test binaries), and `rescue.tar`. Run without `--remote` on a
workstation, it copies `rescue.tar` and a trimmed sysroot (headers, start files, static libraries)
into `build/dist/`, so clang and lld build the same programs locally. Each image's memory disk is
`rescue.tar`, an empty `/dev` for devfs, and every `tests/user/*.c`, built static and appended as
`/usr/tests/abyss/<name>` (rebuilt when its source or xtask changes); the boot tests run them. The
programs check FreeBSD's behavior, not ours, so each also passes on FreeBSD 15.1 itself
(`cc -static` on the server): a check that fails there is wrong. A source that needs a library
says so on a line `Links with: -lthr` in its header comment, and both builds pass it on.
`cargo xtask --remote freebsd-usertests [--arch A] [--test NAME,...] [--usb]` runs the programs,
static and dynamic, on FreeBSD 15.1's release image itself (arm64 in QEMU with the `max` CPU, so with
SVE), so arm64's checks are held to FreeBSD too; `--usb` gives the VM the boot tier's USB set
(bhyve's xHCI tablet on amd64), for `usbtest`. A test whose `Links with:` names a library a
workstation's sysroot lacks (copied by an older `fetch-base`) is left out of the memory disk with a
line saying so.
`freebsd-shell` boots FreeBSD single-user in bhyve and runs `xtask/src/expect.rs`'s `SHELL`
script against its `/rescue/sh`. The boot tier runs the same script against AbyssBSD: each
architecture's `<arch>-shell` case (and `x86_64-bhyve-shell` on the server) boots a normal kernel
to its boot shell on the serial console, runs it, and checks that `exit` powers the machine off.
On the server (which has `makefs`) those cases boot from an NVMe disk whose ESP holds only the
loader, with the root on a `freebsd-ufs` partition (soft updates): all of `base.txz`, with owners
and file flags from its own records, the kernel at `/boot/kernel/kernel`, an `/etc/fstab` naming
the partitions by GPT label, the memory disk's `/usr/tests`, and in `/usr/tests/static` static
`find` and `mtree` (built from `../freebsd-src`, which `--remote` mirrors in part) with the
base's specifications. The loader must load the kernel from UFS2 and the kernel mount it as
root. After `SHELL`, the `UFS_ROOT` script remounts the root read-write (`mount -u -o rw /`),
checks every entry of the base with `mtree` (owners, modes, flags, links, sizes, SHA-256), and
copies a tree with `tar` and `cp -R`. The boot shell there is base's own dynamic `/bin/sh` (the
kernel falls back to `/rescue/sh`), and the `DYNAMIC` script runs base's dynamically linked programs,
`ldd`, rtld itself, and rtld's `LD_*` variables; `freebsd-shell` runs it too, after `SHELL`.
On QEMU, `expect::pciconf` then runs FreeBSD's `pciconf` through `/dev/pci` on the shell VM's
NVMe controller and PCIe root port, whose IDs QEMU fixes (`-l`, `-v`, `-b`, `-c`, `-B`, `-r`, `-w`,
`-a`, `-D`, and as `nobody`).
Then `expect::USBCONFIG` runs FreeBSD's `usbconfig` through `/dev/usbctl` and the `ugen`
nodes on the QEMU USB set (strings, drivers, descriptors, power modes, `do_request`, `reset`,
`set_config`, and as `nobody`), each line what FreeBSD printed for the same devices
(`tests/corpus/freebsd/usb/qemu/usbconfig-ugen.txt`).
`DYNAMIC_TESTS` then runs every `tests/user` program again, built dynamic (a PIE, against the
server's full base) into `/usr/tests/abyss-dynamic`, under `daemon -f` so that each runs as the
kernel tests run them, in a session of its own; a source that says "Built static only" is left out. The
image's entries carry no file flags but those `base.mtree` names, as an installed root (`makefs`
would otherwise copy the extracted files' own). After `exit` powers the machine off, the root must
be clean (`dumpfs`) and `fsck_ffs -f -n` must find nothing.

File systems (on the build server; VFS.md §14):

```
cargo xtask --remote fs-image --fs ufs2|msdos --out IMG [--from DIR] [--size S] [--softdep]
cargo xtask --remote fs-check --fs ufs2|msdos IMG   # fsck read-only; fails unless clean
cargo xtask --remote ufs-verify [--keep]            # lib/fs/ufs against FreeBSD's images of base.txz
cargo xtask crash-test [--rounds N] [--arch A] [--seed S] [--journal]   # soft updates against killed VMs
cargo xtask --remote pjdfstest [--groups chmod,open] [--debug group/NN.t|command]
cargo xtask --remote pjdfstest --baseline           # FreeBSD's results, on the server itself
```

`pjdfstest` boots the UFS2 root (all of `base.txz`, in bhyve on the server) and runs FreeBSD's
pjdfstest, built static from the FreeBSD tree, on `/tmp` (tmpfs) and in `/var/tmp` (UFS2 with
soft updates) at once, through `tests/pjdfstest/run.sh`. Every script's result (its plan, how
many passed, which failed) must be FreeBSD's, as `tests/pjdfstest/freebsd-<fs>.txt` records it,
or a difference `tests/pjdfstest/known-differences.txt` lists with its reason; then the root must
be left clean. `--baseline` reruns FreeBSD's side as root on the server (a new tmpfs and a
`newfs -U` memory disk) with the same program and scripts. `--debug` runs one script under
`sh -x` (or a command of its own) on both file systems, its trace in the serial log. The scripts
need tools `/rescue` lacks; the root image carries static builds of them in `/usr/tests/static`,
and a stand-in for `openssl md5` (which makes the test names) until base's own run (P6).

`crash-test` boots the shell image in QEMU with a UFS2 disk `newfs -U` made, starts a workload
of creates, writes, links, renames, `fsync`s, and removals on it from `/rescue`, and kills QEMU
at a random moment. FreeBSD's `fsck_ffs -p` (on the server, through an `md` device) must then
repair the image alone, run again until `fsck_ffs -f -n` finds nothing; the rounds list what it
repaired. Every other round boots on the crashed image as it is, so the kernel mounts an unclean
file system with soft updates, as FreeBSD does.

With `--journal` the disk is `newfs -j`'s, and the first boot is on one that stock FreeBSD crashed on
(made on the server: a workload on a mounted memory disk, its backing file copied from a ZFS
snapshot). `fsck_ffs -p` must then replay the journal ("SU+J Recovering"), files the workload
`fsync`ed must be whole, and `fsck_ffs -f -n` may find only what a replay leaves on stock's own
journals too; a full preen must repair that alone. Every other round, the guest replays the journal
itself with its `fsck_ffs -p` before the next workload.

`lib/fs/ufs`'s soft-updates tests replay random workloads through a cache that writes buffers back
in random order, and crash at random points. On FreeBSD (`cargo xtask --remote test --tier
unit`), `fsck_ffs -p` preens every crash image; `UFS_SOFT_SEEDS` (workloads per case) and
`UFS_SOFT_CRASHES` (one crash in that many steps, 100) run more. Elsewhere, they check each image
themselves, on `soft-test.img` from `fetch-base` (or the images `UFS_SOFT_IMG` lists), or with
neither on `ufs-test.img` emptied through the engine. The cache leaves some writes under way, as
the kernel's does, and both what a crash may then leave are checked.

`ufs-verify` unpacks all of `base.txz`, images it with `makefs` and (through FreeBSD's UFS, on an
`md` device) with `newfs -U` plus a sparse file. It then walks both images with `lib/fs/ufs` and
compares every entry's mode, owner, size, modification time, contents, and link target with the
tree. `fetch-base` also makes the UFS2 test disk: `ufs-test.img` (`makefs` of `/rescue`, `/lib`,
`/usr/include`) and FreeBSD's `ls -lRnT`, file list, and `md5 -r` of it, mounted read-only. The
boot tests attach the disk read-only as vtbd2, nda1, and ada1, and the kernel test mounts each
with `/rescue/mount` and must print the same. Likewise the ISO 9660 test volume
(`xtask/src/isotest.rs`): `iso-test.iso`, made by `bsdtar --format iso9660` (Rock Ridge and
Joliet; `makefs` writes no Joliet) from a tree with long names, a directory Rock Ridge relocates,
links, modes, and fixed times, and FreeBSD's `ls -aliRnT` of it attached with `mdconfig -t vnode`
and mounted by `mount_cd9660` five ways (Rock Ridge, `-r`, `-r -j`, `-r -j -g`, and with `-U`,
`-G`, `-m`, `-M`), with `md5 -r` of its files. The memory disk carries them under
`/usr/tests/iso`; the kernel test mounts the image the same five ways and must print the same, and
`lib/fs/cd9660`'s host test compares its own listing with them.

`cargo xtask deploy --machine x870e|opi6p [--kernel FILE] [--host H] [--reboot] [--dry-run]` puts
a kernel (a release build, or `--kernel`) on a reference machine that is running AbyssBSD from its
designated disk, and sets BootNext to AbyssBSD's entry. Nothing is written unless `/` is
`gpt/abyssroot`, `gpt/abyssroot` and `gpt/abyssefi` are on one disk, that disk's serial number
(`camcontrol identify`) is the machine's designated one, and the AbyssBSD boot entry's device path
names that `abyssefi` partition. The old kernel is kept as `/boot/kernel/kernel.prev`; the new one's
SHA-256 is checked before and after the move. `--reboot` restarts the machine and waits for it to
come back in AbyssBSD with the same hash; `--dry-run` makes the checks only. The address is the
last known one (both machines take theirs by DHCP): `--host` or `ABYSS_X870E_HOST` /
`ABYSS_OPI6P_HOST` overrides it, and host keys go to `~/.ssh/known_hosts.abyss` (`--known-hosts`).
It does not install AbyssBSD on a blank disk, the loader, or the root file system. That is [INSTALL.md](INSTALL.md), which `cargo xtask --remote install-test --arch <a>` runs as written: the guide's `sh install` blocks onto an empty disk, then a boot of it.

Planned for later phases:

```
cargo xtask test    [--tier compat|full]
cargo xtask perf    [--platform x870e|opi6p] [--compare <rev>]   # PERFORMANCE.md §6
```

- `--remote` mirrors the working tree to the build server with rsync (`~/abyss/src`) and runs
  `cargo xtask` there over `ssh`. The server is `$ABYSS_BUILD_HOST` (default: the ssh alias `abyss-build`). Building UFS2 images (`makefs -t ffs -o version=2`),
  running `fsck_ffs` on images, `abi-check`, and bhyve runs default to remote.
- Until our own `newfs`/`makefs` equivalents exist in Rust, UFS2 root images are built on the server
  from `base.txz` plus our kernel. FAT32 ESPs are built locally by our own `lib/fs/fat` writer, which
  dogfoods that crate.

## 3. Virtual platforms

| Platform | Command shape | Purpose |
|---|---|---|
| QEMU q35 + OVMF | `-machine q35 -cpu max -smp 4 -m 4G -drive if=pflash,...OVMF_CODE.fd` | Primary amd64 dev loop |
| QEMU virt + AAVMF | `-machine virt,gic-version=3,acpi=on -cpu max -smp 4 -m 4G -bios QEMU_EFI.fd` | Primary arm64 dev loop (ACPI on, not DT) |
| QEMU virt (RV64) | `-machine virt,acpi=on,aia=aplic-imsic -bios RISCV_VIRT_CODE.fd` | Day 2 |
| bhyve (UEFI) | `bhyve -c 4 -m 4G -l bootrom,/usr/local/share/uefi-firmware/BHYVE_UEFI.fd …` on the server | Second amd64 hypervisor: different virtio/ACPI quirks |

Devices used in CI configurations: virtio-blk, virtio-net, virtio-rng, NVMe (`-device nvme`), AHCI
(`-device ahci` + `ide-hd`), xHCI + usb-kbd/usb-storage, and `-device isa-debug-exit` (amd64) or
semihosting / PSCI `SYSTEM_OFF` (arm64) so tests can report pass/fail through the exit code.
On arm64, `-device ramfb` gives edk2 a GOP with a linear framebuffer (virtio-gpu's GOP is
blit-only).

The serial console is wired to stdio or a socket for expect-style test drivers written in Rust
inside `tests/`.

## 4. Test pyramid

aarch64's tests in QEMU are on again (2026-12-02). They were off from 2026-12-01 for QEMU's device
access race (§6, "QEMU 10.1 and 10.2"), which QEMU 11 does not have: on the workstation's 11.1.3 the
aarch64 boot tier passed twice running and the forced test of §6 ten times in ten. They need QEMU 11.0
or later; `tests_off` in `xtask/src/qemu.rs` is where a guest's tests are turned off, should one have
to be again.

| Tier | What | Where | When |
|---|---|---|---|
| **Unit** | Pure crates (`lib/`, and those beside drivers): parsers, AML, collections, on-disk formats, TCP state machine, allocator algorithms | Host `cargo test`, plus Miri for `unsafe` crates | Every commit |
| **Property / fuzz** | ELF, GPT, FAT, UFS2, AML, ACPI tables, packet parsers. In-house harness: deterministic PRNG, coverage-free mutation, minimization | Host | Nightly on the server (20 threads) |
| **Kernel unit** | `#[ktest]` functions compiled into a test kernel, run on boot, results over serial | QEMU, both arches | Every commit |
| **Boot** | Loader → kernel → `/rescue/sh` → single-user → multi-user `login:` with expect scripts | QEMU both arches, bhyve | Every commit (fast subset), nightly (full) |
| **Compat** | FreeBSD `kyua` suite inside AbyssBSD, with pass/fail tracked per test against a baseline | bhyve (arm64: the Orange Pi 6 Plus, from P8) | Nightly |
| **Differential** | Same program on AbyssBSD vs FreeBSD 15.1 (server). Compare output and `kdump` traces | Server | Nightly |
| **Performance** | Each phase's benchmark suite on AbyssBSD vs FreeBSD 15.1, same machine and configuration. Fails if any benchmark is more than 2% slower ([PERFORMANCE.md](PERFORMANCE.md)) | bhyve on the server; physical machines from P8 | Nightly, and at each phase exit |
| **Corpus** | `acpidump` DSDT/SSDT blobs from real machines through the AML interpreter. `fsck_ffs` validation of images AbyssBSD wrote | Host + server | Every commit |
| **Hardware** | Boot matrix on physical machines | Lab | Per milestone |

Miri runs on the host from a nightly toolchain with its `miri` component; nothing it checks is
built with that toolchain. The crates with lock-free or pointer-linked code run under it:
`cargo +nightly miri test -p mbuf -p epoch` (about a minute; the stress tests shrink under
`cfg(miri)`).

The boot tier currently runs these configurations, each booting the test loader and test kernel,
running both sets of in-image tests, and ending with a deliberate fatal page fault on the boot
stack's guard page. xtask checks the serial log for the decoded fault, the register dump and a
symbolized backtrace, and checks the VMM's exit status:

| Case | Platform | Also checks |
|---|---|---|
| `x86_64` | QEMU q35 + OVMF | |
| `aarch64` | QEMU virt + edk2, firmware at EL1 | |
| `aarch64-el2` | QEMU virt + edk2, firmware at EL2 | the EL2 stub and drop to EL1 |
| `aarch64-smmu` | QEMU virt with an SMMUv3 (`iommu=smmuv3`) and an `edu` device | `smmu0` translating every device's DMA and MSI-X messages (`dev.smmu.0.dma: 1`); `edu`'s stream aborting with `C_BAD_STE`, then translated, faulting on unmapped IOVAs (IOMMU.md §15–§17) |
| `aarch64-warm-reset`, `x86_64-warm-reset` | QEMU, two boots | the loader saved the first boot's log to `EFI/ABYSS/PREVLOG.TXT` |
| `aarch64-smmu-warm-reset` | QEMU, two boots, SMMUv3 | the first boot shut its devices down (the SMMU quiesced) before the reset |
| `x86_64-watchdog` | QEMU, two boots | the first boot's `watchdogd` patted `ichwd` through `/dev/fido` past its timeout, and once it was killed the watchdog reset the machine |
| `aarch64-panic-reset`, `x86_64-panic-reset` | QEMU, two boots | the first boot panicked with the other CPUs running; they stopped (no "did not stop" line), and after `kern.panic_reboot_wait_time=1` the machine rebooted on its own ("Automatic reboot in 1 seconds" in the saved log); the second boot ran the tests |
| `aarch64-kaslr`, `x86_64-kaslr` | QEMU, three boots | only `kaslr_slide_is_aligned`; the three boots' slides (the kernel's first line) are not all equal (HARDENING.md §1) |
| `x86_64-bhyve` | bhyve + `BHYVE_UEFI` (FreeBSD hosts only; skipped elsewhere) | power-off through UEFI runtime services |
| `aarch64-lowmem`, `x86_64-lowmem` | QEMU with 512 MiB and a 1.5 GiB virtio disk | only `page_cache_larger_than_memory` (`abyss.test.only=`): files totalling twice RAM written to UFS2 (soft updates), each synced and checksummed, then read back; the page cache must give way to new pages and the kernel's own allocations (ARCHITECTURE.md §5.2). The `lowmem:` lines show free pages and the page daemon's counters after each file |

After these come the shell cases (`x86_64-shell`, `aarch64-shell`, `x86_64-bhyve-shell`, above), and
`x86_64-console` and `aarch64-console`: a normal kernel with `boot_multicons=YES`, so
`/rescue/sh` is on `ttyv0`, driven over QMP by the USB keyboard alone and read back from the
screen (`screendump`, each cell matched against the console font). It also types on the virtio
keyboard, reads a USB mouse's evdev node while QMP moves it, and types `exit`, which must power
the machine off.

Last come the multi-user cases (docs/MULTIUSER.md §14), on FreeBSD hosts only (`makefs`):
`x86_64-multiuser` and `aarch64-multiuser` in QEMU, and `x86_64-bhyve-multiuser`. Each boots a
UFS2 root holding all of `base.txz` as FreeBSD's installer leaves it (`rc.conf`, time zone,
`fstab`; root with base's empty password) with `boot_multicons=YES`, and runs
`xtask/src/multiuser.rs`'s script: root logs in on `ttyv0` (typed over QMP, in QEMU) and on the
serial console, checks that `syslogd`, `cron`, and `devd` run, uses a pty, `logger`, and a cron
job, and shuts down with `shutdown -p now`; the root must be left clean. The console's `first use:`
lines outside `tests/multiuser/absent.txt` fail the case, and are written to
`build/<arch>/multiuser*-first-use.txt` either way. Until P6.9 these cases are expected to fail
(`XFAIL`), which does not fail the tier. `cargo xtask --remote freebsd-multiuser` runs the same
script against FreeBSD 15.1's release image configured the same way, on bhyve and QEMU (amd64)
and QEMU (arm64). `cargo xtask --remote test --tier boot --case aarch64-multiuser --iommu` runs
the arm64 case behind an SMMUv3 translating every device, MSI-X included. It is not part of the
tier. Its files are `build/aarch64/multiuser-smmu*` (IOMMU.md §17).

The network cases (docs/NETWORKING.md §16.4) follow, also on FreeBSD hosts only: `x86_64-net` and
`aarch64-net` on QEMU's user-mode network, and `x86_64-bhyve-net` on the server's test bridge.
Each boots the installed root with `bsdinstall`'s lines for a DHCP and SLAAC `vtnet0` and `sshd`,
and runs `xtask/src/net.rs`'s script: the DHCP and SLAAC addresses and default routes, `ping` and
`ping -6` to the router, DNS, `fetch` over HTTPS, `pkg install`, then `ssh` and an `scp` round trip
from the host with a key made for the run.
`cargo xtask --remote freebsd-net` runs the same script against FreeBSD 15.1.

### Differential captures

What a guest puts on the wire must match what FreeBSD 15.1 puts there (docs/NETWORKING.md §16.3;
`xtask/src/netdiff.rs`, `tests/net/`). `cargo xtask --remote netdiff` boots the installed root on
bhyve with a tap on the test bridge, waits for its DHCP and SLAAC addresses, and runs each
scenario in `tests/net/scenarios/NAME.scn` while `tcpdump` captures the tap. A scenario is a
`#` description and `key: value` lines: `filter:` (the capture's filter), `guest:` (the command
on the guest's console), `peer:` (an optional listener the host starts first, such as `nc -l`),
`raw:` (a script from `tests/net/peers/` the scripted peer runs first; see below),
`ports:` (the fixed ports, kept; the others are ephemeral), and `vary:` (what differs between
FreeBSD's own runs: `peer-window`, the window a peer advertises while its application reads, is
blanked on the peer's segments). The capture is decoded with
`tcpdump -n -e -t -v`, one packet per line, and normalized: addresses and MACs become roles
(`GUEST`, `GUEST6`, `GUEST-LL`, `PEER`, ...), ephemeral ports `.eph`, and IP ids, checksums,
flow labels, ICMP echo ids, TCP timestamps, and the absolute sequence and acknowledgement numbers
of SYNs and resets `_`. Each trace goes to `~/abyss/net/<os>/NAME.txt` on the server and is
compared line by line with FreeBSD's, kept in `tests/net/freebsd/`; the first differing line is
reported. `--freebsd` runs FreeBSD's release image instead (to record or check the baseline:
run it twice, compare, and copy the traces into `tests/net/freebsd/`), and `--scenario NAME,...` runs
those. The guest's commands share one boot, so a scenario that changes a sysctl or the host cache
puts it back or starts by clearing it.

What the host's own TCP will not do (lose a segment, report a smaller path MTU, close at the same
moment) a scripted peer does: when a scenario has `raw:`, a second bhyve machine boots on the
bridge, FreeBSD 15.1's networked image with kyua's packages (Python and scapy, kept as
`~/abyss/net/peer.img`), at 10.77.0.2 (`RAW`, outside the bridge's DHCP range) with
`net.inet.tcp.blackhole=2` so its kernel keeps out of the way. Its scripts (`tests/net/peers/`,
on `peer.py`) answer the guest segment by segment and wait for the guest to go quiet before each
answer, so the capture's order does not depend on either side's speed. A script that gives up
says why on `peer-console.log` and fails its scenario.

`cargo xtask --remote kyua-baseline` records FreeBSD 15.1's own kyua results in bhyve, where
AbyssBSD's are compared (8 CPUs, `parallelism=8`). Both systems run it in FreeBSD's own CI's test environment
(`tests/ci/tools/ci.conf` in its tree), as far as it is in scope: `net.fibs=3`; kyua's `ci`,
`fibs = '1 2'`, and `allow_sysctl_side_effects`; `if_epair` loaded at boot; and the packages the
network tests need (Python 3.12 with `pytest`, `scapy`, and `dpkt`, `jq`, `ndisc6`), fetched once
with their dependencies into `~/abyss/kyua/packages/` on the server and added to both roots with
`pkg -r`, their versions listed in each results file's header. `--only` runs part of the suite,
into a separate `-only.txt` file, for checking the harness. Not under QEMU: emulated, the suite takes days
and its timing-sensitive tests measure the emulator; arm64's baseline is taken on the Orange Pi 6
Plus. The release image ships `kyua` and `/usr/tests`. An `rc.local` in a copy of the
multi-user image runs the suite one directory at a time (`bin/cat`, `sys/kern`, ...), keeping each
report on the guest's disk. A panic reboots the guest, the harness boots it again, and the
directory it was in is recorded as `crashed`. The results, one `<program>:<case>` per line with
kyua's result and reason, go to `~/abyss/kyua/` on the server and are kept in
`tests/kyua/freebsd/`. It holds perf's lock, since its eight busy vCPUs would skew a benchmark run.

`cargo xtask --remote kyua` runs the same harness on AbyssBSD: the multi-user image with all of
`tests.txz` under `/usr/tests`, in the same 8-CPU bhyve VM. AbyssBSD halts on a panic, so the
harness watches the console for one (`panic: panicked at`, `fatal trap:`, or the
`ABYSS-TEST-RESULT: FAIL` that ends every report), stops bhyve, and boots again; the cases of the
directory it was in that had not ended are recorded as `crashed`. Every 30 seconds the guest
prints its free pages and the test programs running, so a starved or hung guest shows what it was
doing. On amd64 an NMI makes the kernel print that CPU's backtrace and go on: for a hung guest,
`doas bhyvectl --vm=abyss-<pid> --inject-nmi --cpu=N` for each vCPU (`ls /dev/vmm` names the
VM; QEMU's monitor has `nmi`). `--only bin,sys/kern` runs those directories alone (each prefix matches itself and
everything under it; a test program or a case runs on its own), and `--resume` continues a run
that was stopped. The results go to `~/abyss/kyua/abyss-x86_64-bhyve.txt`, kyua's verbose
report of each directory's failures to `abyss-x86_64-bhyve/failed/`, and the comparison with
FreeBSD's to `abyss-x86_64-bhyve-compare.txt`. For each of ADR-0016's four areas (`sys/kern`,
`lib/libc`, `bin`, `usr.bin`) it counts the cases FreeBSD passes and how many of them AbyssBSD
passes, and the command fails if an area is below 95%, or if a case FreeBSD passes in one of
them fails on AbyssBSD without a line in `tests/kyua/known-failures.txt` (`<program>:<case>`, a
tab, and the reason; a reason starting `timing:` leaves the case out of the comparison altogether,
as its result depends on timing and says nothing). A case FreeBSD passes that has no result here at all (its program's list of cases could not be read, or kyua died before it) counts as a failure with the result `absent`. Such failures outside the four areas are reported but don't fail it, and
lines for cases that now pass are reported as stale. The parts of the suite whose subject AbyssBSD does not have (`tests/kyua/unsupported.txt`: a
directory, program or case each, with the document that excludes it; COMPATIBILITY.md §5) are
counted on a line of their own, and every other case goes into one more rate, "supported", which
must be 90% (VISION's criterion). `cargo xtask kyua-compare --results FILE` holds a results
file to the baseline again after the lists change, without a run. Test programs whose subject comes in a later
phase (`DEFERRED` in `xtask/src/kyua.rs`, empty now) are counted on a line of their own and left out
of the target.

### kyua on the Orange Pi 6 Plus

Stock FreeBSD 15.1 does not run on the board, so arm64's baseline is the closest FreeBSD that does
(PERFORMANCE.md §4): the board's own FreeBSD 16-CURRENT (the `orangepi-6-plus` branch's
`GENERIC-HMP-IOMMU`, as installed on the Crucial disk), running FreeBSD 15.1's arm64 `tests.txz`,
the same test programs AbyssBSD runs. Everything a run keeps is on the Samsung disk's `kyuawork`
partition (`nda1p3`, 64 GB, UFS2): `usr/tests` from `tests.txz`, null-mounted over `/usr/tests`
for the run; `kyua-run.sh` and `kyua.conf` from `tests/kyua/board/`; and per system its results
(`run-<system>/`) and kyua's work directories (`tmp-<system>/`, as `TMPDIR`). The Crucial disk is
written by nothing but kyua's tests themselves. `kyua-run.sh` is the bhyve guest's `rc.local`
loop, started over `ssh` instead of at boot, with kyua's parallelism at the board's 12 CPUs; it
turns FreeBSD's `debug.debugger_on_panic` off for the boot, so a panic reboots it in 15 seconds.
Neither system gets packages (`PATH` is the base system's), so tests needing Python, `scapy`, or
`jq` skip on both, and `net.fibs` stays 1 on both.

`tests/kyua/board/kyua-board.sh fbsd16|abyss WORKDIR`, on the workstation with the board's serial
adapter, logs the serial console into `WORKDIR`, starts the run and starts it again after each
reboot (for AbyssBSD by `BootNext` from FreeBSD, the default boot, which a panic or the watchdog
lands in), and copies `run-<system>/` into `WORKDIR` at the end. `cargo xtask kyua-board --freebsd
--dir WORKDIR/run-fbsd16 --name ...` writes the baseline,
`tests/kyua/freebsd/freebsd-16.0-CURRENT-aarch64-opi6p.txt`; without `--freebsd`, with `--out`,
AbyssBSD's results, compared with it as `kyua` compares bhyve's, against the same
`known-failures.txt`.

### Performance on the Orange Pi 6 Plus

The userland suites (`p4`, `p5`, `p6`) compare AbyssBSD's release kernel with the board's FreeBSD
16-CURRENT built without its debugging options: `GENERIC-HMP-IOMMU-NODEBUG`
(`tests/perf/board/`, the branch's `f12c9f4ee6` with `std.nodebug`), installed on the Crucial disk
as `/boot/kernel.nodebug` and booted one boot at a time with `nextboot -k`, the default kernel
staying as it is. The board's default kernel has `WITNESS` and `INVARIANTS`, which a perf baseline
may not (PERFORMANCE.md §2). One fix is applied to it, `tests/perf/board/rge-transmit-leak.patch`: FreeBSD's
`rge_transmit_if` leaked each frame it refused at a full queue, so `p7`'s UDP sending exhausted the
mbuf clusters within one core class; only `if_rge.ko` is rebuilt and replaced.

`tests/perf/board/perf-run.sh SUITE...`, on the board as root, runs each suite once per core class
(`big`: the A720s at 2.6 and 2.5 GHz, CPUs 0, 1, 10, 11; `mid`: those at 2.3 and 2.2 GHz, 6-9;
`little`: the A520s, 2-5; `all`: `ubench`'s own CPUs 0-7), through `UBENCH_CPUS`. Both kernels run
the same userland, AbyssBSD's root (FreeBSD 15.1's base): FreeBSD mounts it read-only and runs the
suites chrooted into it. Both get a fresh tmpfs `/tmp`, every cluster held at its highest frequency
with `powerd` stopped, FreeBSD's idle held at C1 (WFI, the only idle state AbyssBSD has yet), `cron`
stopped for the run (its `periodic` runs would land in one), and a quiet start (no `periodic` still
running, load under 0.3). `p5` formats the Samsung's `abyssbench` partition (`nda1p4`, 16 GiB),
through `UBENCH_DISK`. Its inputs are in the `kyuawork` partition's `perf/`: `ubench` and its `p6`
build (`ubench-p6`), the arm64 `fsx`, `tree.tar` from arm64's `base.txz`, and `perf-run.sh`.

`p7` (`tests/perf/board/p7-run.sh`, the bhyve suite's benchmarks per core class, `iperf3` on the
class's CPUs, each kernel's NIC interrupts where it binds them) adds `iperf3` and `libiperf.so.0`
from arm64's `iperf3-3.22` package to `perf/`. Its far end is the build server on the LAN
(`PERF_PEER`, 192.168.0.14): for each run `perf-board.sh` starts `iperf3 -s` and `ubench p7.peer`
there from `~/abyss/perf`, under CI's lock, and stops them after. The board's link is 1000BASE-T,
so the bulk throughput benchmarks are capped by the wire on any side that reaches it.

`tests/perf/board/perf-board.sh WORKDIR RUNS SUITE...`, on the workstation, runs it `RUNS` times on
each system, alternating them and which goes first, rebooting between (FreeBSD always leaves
`nextboot` set, so the next FreeBSD boot is the NODEBUG kernel). Each run's output is
`WORKDIR/<side>-<run>.log`; rerun to resume. FreeBSD's side is a golden set, one
directory a suite set in `tests/perf/board/golden/` (`p4-p5-p6`, `p2`, `p7`; three runs each, 2026-11-24),
each with a `MANIFEST` (the suites, FreeBSD's kernel, the date, and a checksum of the `/mnt/perf` files
the suites use): a run whose log is there is copied into `WORKDIR`, so only AbyssBSD's side costs board
time (about 15 minutes a run of `p4` to `p6`, against 35 with FreeBSD's). `perf-board.sh` and
`p2-board.sh` refuse a set whose inputs changed on the board; `ABYSS_GOLDEN=refresh` runs only FreeBSD's
side and rewrites the set (do that when its kernel, `ubench`, `kbench.ko`, or the userland they run
against changes: the checksum does not cover FreeBSD's kernel), `ABYSS_GOLDEN=0` ignores it. `cargo xtask perf --platform opi6p --dir WORKDIR`
writes the report, one table per core class, to `WORKDIR/report.txt`.

`tests/perf/board/p2-board.sh WORKDIR RUNS`, on the workstation with the board's serial adapter
(`/dev/ttyUSB0`), runs the in-kernel suite `p2` the same way, once per core class a run:
FreeBSD's side is `kbench.ko` on the NODEBUG kernel (`kbench-run.sh`, the module in
`kyuawork`'s `perf/`); AbyssBSD's is one boot a class with `abyss.bench=p2 abyss.bench.reboot
abyss.bench.cpus=<coordinator>,<class>` on its command line (`EFI/ABYSS/CMDLINE` on the Samsung's
`abyssefi`, set from FreeBSD and put back to `CMDLINE.noprof` at the end), its results read off the
serial console, after which the board resets into FreeBSD. The coordinator is off the class (an
A520 for the A720 classes, an A720 for the A520s; `all` is 0, then 1-7). The logs are
`perf-board.sh`'s, so `cargo xtask perf --platform opi6p --dir WORKDIR` makes the report.

### The network soak

`cargo xtask --remote net-soak [--duration SECONDS] [--freebsd]` runs `iperf3` between the guest
and the build server over the test bridge, four streams, in one-minute legs: out, in, then both at
once, an hour by default, on the networked root in bhyve. The legs are there because under `--bidir`
alone one way starves, on stock FreeBSD as here (which way differs), and the soak would test only
the other. After five minutes of warm-up, a `dd` asks for more memory than is free, so that what is only
cached gives way, and five idle minutes let `TIME_WAIT` end and the heap's trimming give back what
the load and the `dd` left cached. Then it looks at `netstat -m` and the free and wired pages. It
looks again under load, and after the same `dd` and wait at the end. It fails if mbufs or clusters
stay in use, a request was denied, wired memory grew by more than 4 MiB or free memory fell by more
than 32 MiB between the two idle looks, or the counts did not move under load. `--freebsd` runs the same
script on stock FreeBSD, to compare rates. It is a milestone's check.

`--probe FILE` runs a short script of its own on the same guest and bridge instead (minutes, not
the hour), for investigating: the scripts are in `tests/net/probes/` (`p7-net.sh`: each network
benchmark of suite p7 for 5 seconds), and print `probe` lines, which are all the command prints.
With `--freebsd` it runs on stock FreeBSD, for the same numbers there. `--prof` boots AbyssBSD with
the kernel's profiler, each `kbench` line the script prints ending a report (`--prof-cpu N`: CPU
N's samples only, as for `perf`; `--prof-thread NAME`, `abyss.prof.thread=NAME`: only the samples
of the threads of that name, such as `netisr`).

### Differential tests of command output

The same programs on AbyssBSD and on FreeBSD 15.1 must print the same thing, once what
legitimately differs between two machines is masked (`xtask/src/diff.rs`, `tests/diff/`):

- **Scenarios**: `tests/diff/scenarios/NAME.sh`, shell scripts that set up a known situation
  and print the output of the programs under test. They source `tests/diff/lib.sh`: `spawn
  NAME CMD...` starts a process in the background and names it (its pid is shown as
  `<NAME>`), `helper NAME MODE` starts `diffproc` (`tests/diff/helpers/diffproc.c`, built
  static, the same binary on both systems) in a known state (threads in known sleeps, a
  descriptor of each kind, mappings, a kqueue, a zombie, a reader on an empty pipe, the
  terminal status line, ...) and waits until it is set up, `waitfor PID WCHAN` waits for a
  sleep, and `show CMD...` runs a command and prints it, its output, and its exit status.
  `sorted FIELD HEADER_RE CMD...` does the same but sorts the lines after the header by a
  field (0: the last). Use it where the program sorts by a key the scenario leaves tied (`ps
  -u` by `%CPU`, `top` by `WCPU`): FreeBSD keeps ties in the order it found them, and that
  order changes from run to run, and between amd64 and arm64.
- **The runner**, `tests/diff/run.sh`, runs each scenario in an empty directory under
  `/var/tmp`, under `script(1)` (so it leads a session on a pseudo-terminal of its own), with a
  fixed environment, host name, umask, and login class `daemon`'s limits, and prints its
  output twice between markers: through the normalizer (`diff: | `) and as printed
  (`diff-raw: | `, for reading a mismatch).
- **The normalizer**, `tests/diff/normalize.awk`, one place for every rule, run in each guest
  with FreeBSD's own `awk`. It masks pids (a scenario's processes by name, the others by
  first appearance), thread ids, addresses, times, load averages, CPU percentages, sizes the
  kernel decides (VSZ, RSS, ...), inode numbers, CPU numbers, priorities, kernel stacks,
  reference counts, pseudo-terminal numbers, idle against asleep (`MAXSLP`), `top`'s summary
  of the other processes and memory, and the login class; it keeps structure, columns,
  flags, names, states, and wait channels. Tables are recognized by their header lines, so a
  column is masked by name.
- **FreeBSD's outputs**: `cargo xtask --remote freebsd-diff [--arch A] [--scenario N,...]`
  boots FreeBSD 15.1's release image as the installer leaves it (bhyve on amd64, QEMU on
  arm64) with the scenarios in its root and an `rc.local` that runs them, and writes each
  scenario's normalized output to `tests/corpus/freebsd/diff/ARCH/NAME.txt` in the server's
  mirror; copy them back (`scp 'abyss-build:abyss/src/tests/corpus/freebsd/diff/ARCH/*.txt'
  tests/corpus/freebsd/diff/ARCH/`) and commit them.
- **AbyssBSD's**: the shell cases on the server run every scenario from the boot shell after
  `DYNAMIC` (`diff::DIFF`) and compare each with FreeBSD's recording line for line; a
  scenario whose output differs fails the case, showing the differing lines, unless
  `tests/diff/known-differences.txt` lists it (`NAME` or `ARCH:NAME`, `#` and why). A
  scenario with no recording for the architecture is reported and skipped.

Adding a scenario is dropping its script into `tests/diff/scenarios/` and recording FreeBSD's
output with `freebsd-diff --scenario NAME`. A change to the normalizer needs FreeBSD's
outputs recorded again, as both sides normalize in the guest. `cargo xtask test --tier boot
--case x86_64-bhyve-shell --quick` runs the scenarios without the shell cases' test programs
and `mtree` checks, for a quicker look.

Every machine in the boot tier has the USB and input set ([USB.md](USB.md) §9; bhyve's
`xhci,tablet`). `--no-usb` leaves it out for a quicker run, and `--case NAME` runs one case.

The reset and watchdog cases skip the user-memory tests (`abyss.test.skip=
kernel::tests::user_memory`: the file-system, USB-disk, and user-program tests, most of a run's
time), which the plain cases run; `aarch64-el2` runs them all, as its INTx interrupts are
what they exercise there. The cases run side by side, four at a time (`--jobs N`; `--jobs 1`
runs them one after another), each as its own `xtask test --tier boot --case NAME` with its
output in `build/boot-tier/NAME.out`, printed whole when it ends, longest first. Each case boots
its own copy of its image; images are made one at a time under `build/.image-lock`.

While working on a feature, four environment variables shorten the loop (and pass through
`--remote`):

- `ABYSS_ATF="usr/tests/sys/kern/ptrace_test ..."`: the shell case's `run-atf` runs only those of
  FreeBSD's test directories or programs (from `image::FREEBSD_TESTS`), after making the root
  read-write, and skips the rest of the UFS2 steps. Its verdict covers only what ran.
- `ABYSS_NTP=MINUTES`: the network cases (and `freebsd-net`) run base's `ntpd` that long after
  their other steps, against the router (on the build server, its own `ntpd`), printing a line
  `ntp-sample` a minute with `ntptime`'s offset and frequency, then require `ntpd` to have selected
  the server and the kernel's discipline to be locked (`TIME_OK`, `STA_PLL`).
- `ABYSS_ATF_TIMEOUT=30`: each case's limit instead of kyua's 300 seconds, so that a hang costs
  little.
- `ABYSS_TEST_ONLY=kernel::tests::user_memory::cd9660_reads_as_freebsd_reads_it,...`: the boot
  cases run only those kernel tests (the kernel's `abyss.test.only`), each name a prefix of the
  tests' paths.
- `ABYSS_PERF_CMDLINE="vm.pmap.pg_ps_enabled=0"`: more words for AbyssBSD's command line in a
  `perf` run, to measure a switch against the same run without it.
- `ABYSS_REMOTE_DIR=abyss/src-other`: the server mirror to use instead of `abyss/src`, for a second
  worktree whose remote runs would otherwise overwrite the first's.

None of them is for a milestone's runs.

### Rules

- Tests are deterministic. Time, randomness, and SMP interleavings are seeded and logged.
- Each bug fix comes with a regression test at the lowest tier that can catch it.
- The `kyua` pass rate is a ratchet: a nightly run that regresses a previously passing test fails
  the build.
- Performance is a ratchet too: once a benchmark has gated a phase, a nightly run where it is more
  than 2% slower than FreeBSD fails the build.

## 5. Continuous integration

The project starts with a **self-hosted pipeline on the build server** (no external CI service is
required):

1. CI runs at milestone exits, not on every push: a full run takes about half an hour (the
   boot tier's cases side by side), too long to gate each change. Pushing a tag `exit/<milestone>` (`exit/u6`, `exit/p6`) to the server's bare
   repo (`~/abyss/repo.git`) triggers `tools/ci/post-receive`, which runs
   `cargo xtask test --tier all` (unit tests, then boot tests in QEMU and bhyve; aarch64's are
   off, §4)
   on the tagged commit in a persistent work tree, `~/abyss/ci-work`. Runs are serialized, and
   each one writes `~/abyss/ci/<time>-<milestone>-<rev>.log` ending in `PASS` or `FAIL`. A push
   to `main` only updates the repository. Between exits, a change runs the tests that cover it:
   `cargo xtask check`, the unit tests of the crates it touches, and the boot tier (or one arch
   of it) when it changes kernel behavior. Only CI and `perf` take the lock; `freebsd-record`
   runs beside them. To set it up locally: `git remote add build abyss-build:abyss/repo.git`;
   an exit is `git tag -a exit/u6 -m "U.6 exit" && git push build exit/u6`. To reinstall the
   hook, copy `tools/ci/post-receive` to `~/abyss/repo.git/hooks/post-receive`.
2. A nightly `cron` job runs `cargo xtask test --tier full` plus fuzzing for a fixed time budget,
   then `cargo xtask perf --suite all` with nothing else running on the server.
3. Results go to `~/abyss/ci/<date>/`, with a simple HTML summary generated by `xtask`.

If the project moves to a hosted forge later, the same `xtask` entry points are used and the
pipeline definition stays thin.

## 6. Debugging

- `cargo xtask run --gdb` starts QEMU with `-s -S`, boots with `kaslr=0`, and prints a ready-to-use
  `gdb` command line with the kernel symbol file.
- The kernel mirrors its console into a persistent RAM ring. After a reset, the loader saves the
  previous boot's log to `EFI/ABYSS/PREVLOG.TXT` on the ESP (the X870E has no serial port). Each
  boot the loader also writes what it found to `EFI/ABYSS/LOGRING.TXT` (why there was no log, and
  the first bytes of memory that held no ring), and the kernel says in `dmesg` whether a log was
  saved. QEMU keeps RAM across a reset; a real machine need not
  ([HARDWARE.md §4](HARDWARE.md#4-board-profile-orange-pi-6-plus-cix-p1--sky1)).
- Panics print a symbolized backtrace. Frame pointers are kept in all kernel builds
  (`-C force-frame-pointers=yes`).
- Serial logs from all test runs are kept as artifacts.
- **QEMU 10.1 and 10.2's TCG can send a guest's device access to the wrong device.** Seen only
  in `aarch64` runs (this workstation runs `x86_64` under KVM, which the race is not in); the
  code is TCG's, for any guest. The build server's QEMU is 11.1.2. A run dies early in boot, while
  drivers attach and the PCI memory map changes (a function's decoding turned on or off), in one
  of three ways: a synchronous external abort in an MMIO or
  ECAM read (`esr 0x96000010`); QEMU stopping on `iotlb_to_section: Assertion 'section_index <
  d->map.sections_nb' failed`; or QEMU stopping in another device's own check, seen as
  `msix_table_mmio_write: Assertion ... failed`. Rerun the case.
  - **Cause** (QEMU 10.2.2's `system/physmem.c` and `accel/tcg/cputlb.c`, read to diagnose it). A
    CPU's translation cache keeps a device page as a number in the memory map's table.
    `iotlb_to_section` looks the number up in the map as it is now, while a change of map only
    queues each other CPU's cache flush (`tcg_commit`). Until a CPU runs it, its old numbers name
    other entries, or none. 10.0 looked them up in a copy of the map that each CPU replaced as it
    flushed.
  - **Shown** by the core dump of the MSI-X case (2026-11-30). The guest's 4-byte write of 2 was to
    `nvme0`'s admin submission queue doorbell (BAR 0 + 0x1000), an ordinary write. Its CPU had
    two flushes still queued, and its cached number, 161, was no longer that page's (170). QEMU
    gave the write to the other NVMe controller's MSI-X table, at offset 0x1000 of its 0x410
    bytes. (Entry 161 in the map as dumped is an MSI-X pending array, not that table: the map
    changed again between the lookup and the assertion.) The `iotlb_to_section` assertion is a stale number past the end of a map that has since
    shrunk, by its own condition. That the external abort is the same race (a number that now
    names an unmapped entry) fits the code and was not caught in a core dump.
  - **Not a kernel defect.** FreeBSD attaches one device at a time; this kernel attaches in
    parallel, so one CPU changes the map while another uses a device. A kernel that makes the map
    change less is hit less: virtio's first reset once read an undecoding function's status
    1,000,000 times (8 million reads a boot) before drivers turned decoding on first, which was a
    defect of its own. The crash has happened again since that fix.
  - QEMU 11.0 and 11.1.2 keep a pointer to the map's entry in place of the number, which by their
    source removes this race. The upstream change appears to have been made for another fault (an
    address space mismatch); no report of this race was found. The forced test below ran 20 times
    on the build server's 11.1.2 (a FreeBSD host, where 10.2's rate was never measured): no
    external abort and no QEMU assertion in any run.
  - **Use QEMU 11.0 or later for aarch64.** On the workstation's 11.1.3 (Fedora 45, 2026-12-02) the
    forced test passed 10 times in 10 and the aarch64 boot tier twice running, with no external
    abort, QEMU assertion, or `nvme0` fatal status; the tests it hit, off since 2026-12-01, are on
    again (§4).
  - In a forced test (a kernel changing the map continuously), 2 of 6 runs stopped on the
    `iotlb_to_section` assertion with a TCG thread per CPU, and it did not occur in 6 runs with
    `-accel tcg,thread=single`: too few to say that prevents it. The tiers do not use it.
- **Open: `rw_waiting_writer_goes_before_late_readers` failed once** (2026-11-30, "a late reader
  came before the writer"), in one of those forced `thread=single` runs. Not explained: the test
  gives its writer 400 ms to go to sleep, which that setting may not have, but nothing shows that
  is what happened.
- **Open: `nvme0: attach failed: Device("controller fatal status")`** in the `aarch64` case, which
  then fails for want of the disk. Seen three times on 2026-11-30 (twice before the day's USB
  work), each just as `pcib1` and the function behind it were attaching; the case then passed 3
  times running. A register write of the controller's setup sent to another device, as above, would
  explain it without any QEMU check firing, but nothing shows that, and a defect in `nvme` is not
  ruled out. QEMU's `pci_nvme_err_*` trace events should say why it set the status. It and the
  lock test's failure were seen only under aarch64 in QEMU 10.2, and neither in the 2026-12-02 runs
  on 11.1.3.
- A QEMU boot case that times out is paused and its log ends with every CPU's registers and its
  frame-pointer chain (`xtask: CPU#n at PC, returns to ...`), read through the monitor. Subtract
  the `slide` the loader logged and symbolize them with `llvm-addr2line -f -i -e` on the kernel
  (`target/ktest/<target>/debug/kernel`).
