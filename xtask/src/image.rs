// SPDX-License-Identifier: BSD-2-Clause
//! Disk images: a GPT disk with a FAT32 EFI System Partition holding the
//! loader at the removable-media boot path, the kernel at
//! `EFI/ABYSS/KERNEL`, the command line at `EFI/ABYSS/CMDLINE`, and the
//! memory disk (FreeBSD's `/rescue` and our test programs as a ustar
//! archive, once `cargo xtask fetch-base` has run) at `EFI/ABYSS/MD`.
//!
//! A UFS2 root variant (on FreeBSD, where `makefs` is) puts all of
//! `base.txz` and the kernel (`/boot/kernel/kernel`) on a `freebsd-ufs`
//! partition after the ESP, where the loader looks first; the kernel
//! mounts it as root, and there is no memory disk.
//!
//! Images are reproducible: GUIDs and the volume serial derive from stable
//! names, and FAT timestamps are fixed.

use std::fs;
use std::path::PathBuf;

use crate::arch::Arch;
use crate::build;
use crate::cli::Args;
use crate::util::{self, Result};

const MIB: usize = 1 << 20;
const DISK_BYTES: usize = 384 * MIB;
/// The ESP starts 1 MiB in, the usual alignment.
const ESP_FIRST_LBA: u64 = 2048;
/// Room for the debug kernel (about 210 MB unstripped, with the in-kernel
/// tests, on aarch64) and the memory-disk root.
const ESP_BYTES: usize = 320 * MIB;

pub(crate) fn cmd(mut args: Args) -> Result<()> {
    let arch = Arch::one_from_args(&mut args)?;
    let opts = build::Options::from_args(&mut args);
    let cmdline = args.take_value("--cmdline")?.unwrap_or_default();
    let root = args.take_value("--root")?;
    let key = args.take_value("--authorized-key")?;
    args.finish()?;
    let path = match root.as_deref() {
        None | Some("md") => build(arch, opts, &cmdline)?,
        // The multi-user boot's root, as the `<arch>-multiuser` cases
        // boot it (makefs: FreeBSD only, so `--remote`): for a board.
        Some("installed") => {
            let cmdline = if cmdline.is_empty() {
                "boot_multicons=YES boot_serial=YES"
            } else {
                &cmdline
            };
            let _lock = lock()?;
            build_installed_root(arch, opts, cmdline)?
        }
        // That, on the network with `sshd` and root's key
        // (`--authorized-key`, the public key's text): for a board.
        Some("board") => {
            let key = key.ok_or("--root board needs --authorized-key <public key>")?;
            let cmdline = if cmdline.is_empty() {
                "boot_multicons=YES boot_serial=YES"
            } else {
                &cmdline
            };
            let _lock = lock()?;
            ufs_root(arch, opts, cmdline, Root::Board, Some(&key))?
        }
        // What docs/INSTALL.md puts on a disk: the base as the installer
        // leaves it and the kernel, with none of the test programs.
        Some("release") => {
            let cmdline = if cmdline.is_empty() {
                "boot_multicons=YES boot_serial=YES"
            } else {
                &cmdline
            };
            let _lock = lock()?;
            build_release_root(arch, opts, cmdline)?
        }
        Some(other) => {
            return Err(format!("unknown root `{other}` (md, installed, board, release)").into());
        }
    };
    println!("{}", path.display());
    Ok(())
}

/// The files to put on the ESP, and a UFS2 image for a root partition.
#[derive(Debug)]
struct Contents<'a> {
    loader: &'a [u8],
    /// On the ESP; `None` when the UFS2 root holds it.
    kernel: Option<&'a [u8]>,
    cmdline: &'a str,
    md: Option<&'a [u8]>,
    ufs: Option<&'a [u8]>,
    /// The GPT labels of the ESP and the root.
    labels: (&'static str, &'static str),
}

/// Holds `build/`'s images to one maker at a time across processes (the
/// boot tier runs its cases side by side): taken around building an image
/// and copying it to a case's own name, released when dropped.
pub(crate) fn lock() -> Result<fs::File> {
    let dir = util::root().join("build");
    fs::create_dir_all(&dir)?;
    let f = fs::File::create(dir.join(".image-lock"))?;
    f.lock()?;
    Ok(f)
}

/// Builds the loader, the kernel, and the disk image, returning the image's
/// path.
pub(crate) fn build(arch: Arch, opts: build::Options, cmdline: &str) -> Result<PathBuf> {
    build_with(arch, opts, cmdline, &[])
}

/// As [`build`], with `extra` files (path on the memory disk, file here)
/// added to the memory disk.
pub(crate) fn build_with(
    arch: Arch,
    opts: build::Options,
    cmdline: &str,
    extra: &[(&str, &std::path::Path)],
) -> Result<PathBuf> {
    let images = build::all(arch, opts)?;
    let read = |p: &PathBuf| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let (loader, kernel) = (read(&images.loader)?, read(&images.kernel)?);
    let md = crate::base::md_image(arch, extra)?;
    let cmdline = with_shell(cmdline);
    let disk = make_disk(
        arch,
        &Contents {
            loader: &loader,
            kernel: Some(&kernel),
            cmdline: &cmdline,
            md: md.as_deref(),
            ufs: None,
            labels: ("efiboot0", "rootfs0"),
        },
    )?;
    let dir = util::root().join("build").join(arch.to_string());
    fs::create_dir_all(&dir)?;
    let name = if opts.ktest {
        "disk-ktest.img"
    } else {
        "disk.img"
    };
    let path = dir.join(name);
    fs::write(&path, &disk)?;
    Ok(path)
}

/// `cmdline` with `abyss.shell=1` unless it says otherwise: the memory
/// disk's and the test root's cases are typed at the boot shell, not
/// init's logins (the installed root's are).
fn with_shell(cmdline: &str) -> String {
    if cmdline.contains("abyss.shell") {
        cmdline.to_owned()
    } else {
        format!("abyss.shell=1 {cmdline}").trim_end().to_owned()
    }
}

/// The UFS2 root's `/etc/fstab`: its partitions by GPT label, as
/// FreeBSD's installer writes it.
fn fstab(efi: &str, root: &str) -> String {
    format!(
        "# Device\t\tMountpoint\tFStype\tOptions\tDump\tPass#\n\
         /dev/gpt/{root}\t/\t\tufs\trw\t1\t1\n\
         /dev/gpt/{efi}\t/boot/efi\tmsdosfs\trw\t2\t2\n"
    )
}

/// Where the root image keeps the static tools.
pub(crate) const STATIC_TOOLS: &str = "usr/tests/static";
/// Where the root keeps `tests/user`'s programs dynamically linked.
pub(crate) const DYNAMIC_TESTS: &str = "usr/tests/abyss-dynamic";
/// The parts of FreeBSD's `/usr/tests` (from `tests.txz`) the root holds.
/// FreeBSD's test directories the root image carries and `run-atf` runs
/// (`atf_verdict` holds their results to FreeBSD's).
/// A directory or a single program.
pub(crate) const FREEBSD_TESTS: &[&str] = &[
    "usr/tests/sys/sound",
    "usr/tests/lib/libthr",
    "usr/tests/lib/libc/gen",
    "usr/tests/lib/libc/sys/msgctl_test",
    "usr/tests/lib/libc/sys/msgget_test",
    "usr/tests/lib/libc/sys/msgrcv_test",
    "usr/tests/lib/libc/sys/msgsnd_test",
    "usr/tests/sys/kern/sysv_test",
    "usr/tests/sys/posixshm",
    "usr/tests/sys/kqueue",
    "usr/tests/sys/kern/pipe",
    "usr/tests/sys/kern/timerfd",
    "usr/tests/lib/libc/sys/clock_gettime_test",
    "usr/tests/lib/libc/sys/clock_nanosleep_test",
    "usr/tests/lib/libc/sys/getitimer_test",
    "usr/tests/lib/libc/sys/kevent_test",
    "usr/tests/lib/libc/sys/nanosleep_test",
    "usr/tests/lib/libc/sys/poll_test",
    "usr/tests/lib/libc/sys/select_test",
    "usr/tests/lib/libc/sys/sigtimedwait_test",
    "usr/tests/lib/libc/sys/timer_create_test",
    "usr/tests/sys/kern/unix_dgram",
    "usr/tests/sys/kern/unix_passfd_dgram",
    "usr/tests/sys/kern/unix_passfd_stream",
    "usr/tests/sys/kern/unix_seqpacket_test",
    "usr/tests/sys/kern/unix_stream",
    "usr/tests/sys/kern/socket_msg_trunc",
    "usr/tests/sys/kern/socket_msg_waitall",
    "usr/tests/sys/kern/shutdown_dgram",
    "usr/tests/sys/kern/listener_wakeup",
    "usr/tests/lib/libc/sys/bind_test",
    "usr/tests/lib/libc/sys/connect_test",
    "usr/tests/lib/libc/sys/getsockname_test",
    "usr/tests/lib/libc/sys/socketpair_test",
    "usr/tests/sys/kern/tty",
    "usr/tests/sys/kern/tty_pts",
    "usr/tests/lib/libc/ttyio",
    "usr/tests/lib/libutil/forkpty_test",
    "usr/tests/lib/libc/sys/setuid_test",
    "usr/tests/lib/libc/sys/issetugid_test",
    "usr/tests/lib/libc/sys/getlogin_test",
    "usr/tests/lib/libc/sys/setrlimit_test",
    "usr/tests/lib/libc/sys/kill_test",
    "usr/tests/lib/libc/sys/getgroups_test",
    "usr/tests/lib/libc/sys/chroot_test",
    "usr/tests/lib/libc/sys/mlock_test",
    "usr/tests/sys/kern/reaper",
    "usr/tests/sys/kern/pdeathsig",
    // What `exec_inherit` runs (from `srcdir`), not a test itself.
    "usr/tests/sys/kern/pdeathsig_helper",
    "usr/tests/sys/kern/logsigexit_test",
    "usr/tests/sys/kern/procdesc",
    "usr/tests/sys/kern/sysctl_security_jail_children",
    "usr/tests/sys/kern/jailmeta",
    "usr/tests/sys/kern/jaildesc",
    "usr/tests/sys/kern/jail_lookup_root",
    "usr/tests/sys/kern/ktrace_test",
    "usr/tests/sys/kern/ptrace_test",
    "usr/tests/sys/capsicum",
    "usr/tests/usr.sbin/jail",
    "usr/tests/usr.bin/procstat",
    "usr/tests/sys/kern/ktls_test",
    "usr/tests/sys/aio",
];

/// `ABYSS_ATF`: while working on a feature, the test directories (of
/// [`FREEBSD_TESTS`], space-separated) `run-atf` runs instead of all of
/// them; the shell case then runs only those (see docs/BUILD-AND-TEST.md).
pub(crate) fn atf_only() -> Option<Vec<String>> {
    let v = std::env::var("ABYSS_ATF").ok()?;
    let dirs: Vec<String> = v.split_ascii_whitespace().map(str::to_owned).collect();
    (!dirs.is_empty()).then_some(dirs)
}

/// Where the root image keeps pjdfstest.
pub(crate) const PJDFSTEST: &str = "usr/tests/pjdfstest";

/// Stands in for `openssl md5`, which pjdfstest's scripts use to make
/// names, until base's own `openssl` can run (P6).
const OPENSSL_MD5: &str = "#!/bin/sh\n\
                           [ \"$*\" = md5 ] || { echo \"openssl: only md5 here\" >&2; exit 1; }\n\
                           exec md5\n";

/// Runs FreeBSD's test programs as kyua would (docs/MULTIUSER.md §14):
/// those a directory's Kyuafiles list (ATF and plain programs), or a
/// program named itself. Each case runs in its own directory, killed after
/// 300 seconds (kyua's default timeout), with `TMPDIR` its directory and, if it requires an
/// unprivileged user, as `tests` (as kyua does with
/// `unprivileged_user=tests`), with a line `atf: <path under
/// /usr/tests>:<case> <result>` per case: an ATF program's result as it
/// wrote it, a plain program's (one case, `main`) from its exit as kyua
/// reports it.
const RUN_ATF: &str = r#"#!/bin/sh
progs() {
	for d in @DIRS@; do
		if [ -d $d ]; then
			for k in $(/usr/tests/static/find $d -name Kyuafile); do
				sed -n "/required_kmods/!s|^atf_test_program{name=\"\([^\"]*\)\".*|atf:${k%/*}/\1|p" $k
				sed -n "s|^atf_test_program{name=\"\([^\"]*\)\".*required_kmods=\"\([^\"]*\)\".*|atf=\2:${k%/*}/\1|p" $k
				sed -n "/required_programs/!s|^plain_test_program{name=\"\([^\"]*\)\".*|plain:${k%/*}/\1|p" $k
				sed -n "s|^plain_test_program{name=\"\([^\"]*\)\", required_programs=\"\([^\"]*\)\".*|plain=\2:${k%/*}/\1|p" $k
			done
		else
			echo "atf:$d"
		fi
	done
}
for e in $(progs); do
	kind=${e%%:*}
	p=${e#*:}
	[ -x "$p" ] || continue
	echo "atf-prog: ${p#/usr/tests/} free=$(/sbin/sysctl -n vm.stats.vm.v_free_count 2> /dev/null)"
	# A plain program's required programs, as kyua checks them; an ATF
	# program's required modules (none load here), for each of its cases.
	pkmods=
	case $kind in
	atf=*)
		pkmods=${kind#atf=}
		kind=atf
		;;
	plain=*)
		need=${kind#plain=}
		kind=plain
		if ! command -v $need > /dev/null 2>&1; then
			echo "atf: ${p#/usr/tests/}:main skipped: Required program '$need' not found in PATH"
			continue
		fi
		;;
	esac
	if [ $kind = plain ]; then
		cases=main
	else
		cases=$($p -l | sed -n 's/^ident: //p')
	fi
	for c in $cases; do
		echo "atf-case: ${p#/usr/tests/}:$c"
		w=$(mktemp -d /tmp/atf.XXXXXX)
		# As kyua with `unprivileged_user=tests`: a case that requires
		# an unprivileged user runs as `tests`.
		u=
		[ $kind = atf ] && u=$($p -l | sed -n "/^ident: $c\$/,/^\$/s/^require.user: //p")
		# Of FreeBSD CI's configuration (kyua.rs's KYUA_CONF), `ci` and
		# `allow_sysctl_side_effects` are defined here, and no modules
		# are loaded: a case that needs more is skipped, as kyua
		# reports it.
		if [ $kind = atf ]; then
			cfg=$($p -l | sed -n "/^ident: $c\$/,/^\$/s/^require.config: //p")
			miss=
			for v in $cfg; do
				case $v in
				ci|allow_sysctl_side_effects) ;;
				*) miss=${miss:-$v} ;;
				esac
			done
			if [ -n "$miss" ]; then
				echo "atf: ${p#/usr/tests/}:$c skipped: Required configuration property '$miss' not defined"
				rmdir $w
				continue
			fi
			kmods=$($p -l | sed -n "/^ident: $c\$/,/^\$/s/^require.kmods: //p")
			kmods=${kmods:-$pkmods}
			# One loaded at boot (`snd_dummy_load=yes`) is there.
			missing=
			for m in $kmods; do
				/sbin/kldstat -q -n $m.ko 2> /dev/null || missing="$missing $m"
			done
			kmods=${missing# }
			if [ -n "$kmods" ]; then
				echo "atf: ${p#/usr/tests/}:$c skipped: Required kmods are not loaded: $kmods."
				rmdir $w
				continue
			fi
		fi
		as="/usr/tests/static/asuser -"
		if [ "$u" = unprivileged ]; then
			chown tests $w
			as="/usr/tests/static/asuser tests"
		fi
		if [ $kind = plain ]; then
			(cd $w && TMPDIR=$w exec $as $p) > $w.out 2>&1 &
		else
			(cd $w && TMPDIR=$w exec $as $p -v ci=true -v allow_sysctl_side_effects=1 -r $w.res -s ${p%/*} $c) > $w.out 2>&1 &
		fi
		pid=$!
		# The watchdog takes its `sleep` with it when told to go.
		(trap 'kill $sp 2> /dev/null; exit 0' TERM; sleep @TIMEOUT@ & sp=$!; wait $sp && kill -9 $pid 2> /dev/null) &
		watch=$!
		wait $pid
		st=$?
		kill $watch 2> /dev/null
		# A case with a cleanup routine has it run after its body, in
		# the same directory and as the same user, as kyua does.
		if [ $kind = atf ] && [ -n "$($p -l | sed -n "/^ident: $c\$/,/^\$/s/^has.cleanup: true$/y/p")" ]; then
			(cd $w && TMPDIR=$w exec $as $p -v ci=true -v allow_sysctl_side_effects=1 -s ${p%/*} $c:cleanup) >> $w.out 2>&1
		fi
		r=
		if [ $kind = plain ]; then
			if [ $st -eq 0 ]; then
				r=passed
			elif [ $st -gt 128 ]; then
				r="broken: Received signal $((st - 128))"
			else
				r="failed: Returned non-success exit status $st"
			fi
		else
			# `read`, not `head`: base's `head` needs Casper (P6.5).
			[ -f $w.res ] && read -r r < $w.res
		fi
		echo "atf: ${p#/usr/tests/}:$c ${r:-broken: no result}"
		# What a case that did not pass said, for the log.
		case "$r" in
		passed*|skipped*|expected_failure*) ;;
		*) while read -r l; do echo "atf-out: $l"; done < $w.out ;;
		esac
		rm -rf $w $w.res $w.out
	done
done
echo atf-done-$((6*7))
"#;

/// As [`build`], with the root on a UFS2 partition that `makefs` makes
/// (FreeBSD only), with soft updates: all of `base.txz` (owners and flags
/// from its specification), the kernel at `/boot/kernel/kernel`, an
/// `/etc/fstab`, the memory disk's `/usr/tests`, in [`STATIC_TOOLS`]
/// static `find`, `mtree`, and what pjdfstest's scripts need, with the
/// base's specifications (`base.mtree` for owners, modes, and flags;
/// `base-data.mtree` for sizes and digests), and pjdfstest in
/// [`PJDFSTEST`]. The loader finds the kernel there and
/// hands the kernel the fstab's root; there is no memory disk.
pub(crate) fn build_ufs_root(arch: Arch, opts: build::Options, cmdline: &str) -> Result<PathBuf> {
    ufs_root(arch, opts, cmdline, Root::Tests, None)
}

/// The root docs/INSTALL.md installs: [`build_installed_root`]'s system
/// without the test programs, and with GPT labels (and an `fstab`) that do
/// not collide with a FreeBSD installation's on the same machine.
pub(crate) fn build_release_root(
    arch: Arch,
    opts: build::Options,
    cmdline: &str,
) -> Result<PathBuf> {
    ufs_root(arch, opts, cmdline, Root::Release, None)
}

/// As [`build_ufs_root`], with what FreeBSD's installer adds to the base
/// ([`crate::multiuser::installed_files`]): the multi-user boot's root
/// (docs/MULTIUSER.md §14).
pub(crate) fn build_installed_root(
    arch: Arch,
    opts: build::Options,
    cmdline: &str,
) -> Result<PathBuf> {
    ufs_root(arch, opts, cmdline, Root::Installed, None)
}

/// As [`build_installed_root`], with the installer's lines for a DHCP and
/// SLAAC `vtnet0` and `sshd` ([`crate::net`]): the networked boot's root
/// (docs/NETWORKING.md §16.4).
pub(crate) fn build_net_root(arch: Arch, opts: build::Options, cmdline: &str) -> Result<PathBuf> {
    ufs_root(arch, opts, cmdline, Root::Net, None)
}

/// As [`build_installed_root`], with all of FreeBSD's `/usr/tests` (from
/// `tests.txz`): the root `cargo xtask kyua` runs the suite on
/// (docs/MULTIUSER.md §14).
pub(crate) fn build_kyua_root(arch: Arch, opts: build::Options, cmdline: &str) -> Result<PathBuf> {
    ufs_root(arch, opts, cmdline, Root::Kyua, None)
}

/// `LINKER_HINTS_VERSION` (sys/sys/linker.h).
const LINKER_HINTS_VERSION: i32 = 1;

/// Which UFS2 root to make.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Root {
    /// The base and the test programs.
    Tests,
    /// That, as the installer leaves it.
    Installed,
    /// That, with a network interface and `sshd` configured.
    Net,
    /// That, with the whole of FreeBSD's test suite.
    Kyua,
    /// The installed root on whatever network a board has, with `sshd`
    /// and root's key ([`crate::net::board_files`]).
    Board,
    /// The installed root alone: no test programs.
    Release,
}

impl Root {
    /// The GPT labels of the ESP and the root.
    const fn labels(self) -> (&'static str, &'static str) {
        match self {
            Root::Release => ("abyssefi", "abyssroot"),
            _ => ("efiboot0", "rootfs0"),
        }
    }
}

fn ufs_root(
    arch: Arch,
    opts: build::Options,
    cmdline: &str,
    root: Root,
    authorized_key: Option<&str>,
) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let images = build::all(arch, opts)?;
    let read = |p: &PathBuf| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let loader = read(&images.loader)?;
    let dir = util::root().join("build").join(arch.to_string());
    let name = match root {
        Root::Tests => "ufsroot",
        Root::Installed => "installedroot",
        Root::Net => "netroot",
        Root::Kyua => "kyuaroot",
        Root::Board => "boardroot",
        Root::Release => "releaseroot",
    };
    let tests = root != Root::Release;
    // What goes over the base: made afresh each time.
    let stage = dir.join(name);
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(stage.join("boot/kernel"))?;
    fs::create_dir_all(stage.join("etc"))?;
    fs::copy(&images.kernel, stage.join("boot/kernel/kernel"))?;
    // The kernel has no modules: `kldxref`'s hints hold just their
    // version (`LINKER_HINTS_VERSION`), which `devmatch` reads quietly.
    fs::write(
        stage.join("boot/kernel/linker.hints"),
        LINKER_HINTS_VERSION.to_le_bytes(),
    )?;
    let (efi_label, root_label) = root.labels();
    fs::write(stage.join("etc/fstab"), fstab(efi_label, root_label))?;
    if root != Root::Tests {
        let full = crate::base::full(arch)?;
        let files = if root == Root::Net {
            crate::net::installed_files(&full)?
        } else if root == Root::Board {
            crate::net::board_files(&full, authorized_key.unwrap_or_default())?
        } else {
            crate::multiuser::installed_files(&full)?
        };
        for (path, mode, data) in files {
            let dst = stage.join(path);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dst, data)?;
            fs::set_permissions(&dst, fs::Permissions::from_mode(mode))?;
        }
        // sshd refuses keys in a directory others can read.
        let ssh = stage.join("root/.ssh");
        if ssh.is_dir() {
            fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
        }
    }
    if tests {
        stage_tests(arch, root, &dir, name, &stage)?;
    }
    // Owners and modes for what the base's specification lacks.
    let base_spec = fs::read_to_string(crate::base::spec(arch)?)?;
    let known: std::collections::HashSet<&str> = base_spec
        .lines()
        .filter_map(|l| l.split_ascii_whitespace().next())
        .collect();
    // Entries without flags get none: makefs would otherwise copy the
    // extracted files' own, and ZFS (the build server's) marks every new
    // file `uarch`, which an installed root has not.
    let (signature, entries) = base_spec
        .split_once('\n')
        .filter(|(first, _)| first.starts_with("#mtree"))
        .unwrap_or(("#mtree", &base_spec));
    let mut spec = format!("{signature}\n/set flags=none\n{entries}");
    add_spec(&stage, &stage, &known, &mut spec)?;
    let spec_path = dir.join(format!("{name}.mtree"));
    fs::write(&spec_path, spec)?;

    let img = dir.join(format!("{name}.img"));
    let _ = fs::remove_file(&img);
    util::run(
        std::process::Command::new("makefs")
            .args(["-t", "ffs", "-o", "version=2,softupdates=1"])
            // Room for the tests to write; in the kyua root, also for the
            // packages its harness adds (Python, Perl: about 350 MB in
            // 10,000 files). `-b` counts bytes.
            .args(match root {
                Root::Kyua => ["-b", "1g", "-f", "30000"],
                // `ABYSS_ROOT_FREE=6g`: room for a package set (a graphics
                // stack is a few gigabytes), for a development image.
                _ => match std::env::var("ABYSS_ROOT_FREE") {
                    Ok(v) if !v.is_empty() => {
                        ["-b", Box::leak(v.into_boxed_str()) as &str, "-f", "100000"]
                    }
                    _ => ["-b", "25%", "-f", "25%"],
                },
            })
            .arg("-F")
            .arg(&spec_path)
            .arg(&img)
            .arg(crate::base::full(arch)?)
            .arg(&stage),
    )?;
    let ufs = read(&img)?;
    fs::remove_file(&img)?;
    let cmdline = match root {
        Root::Tests => with_shell(cmdline),
        Root::Installed | Root::Net | Root::Kyua | Root::Board | Root::Release => {
            cmdline.to_owned()
        }
    };
    let disk = make_disk(
        arch,
        &Contents {
            loader: &loader,
            kernel: None,
            cmdline: &cmdline,
            md: None,
            ufs: Some(&ufs),
            labels: root.labels(),
        },
    )?;
    let path = dir.join(match root {
        Root::Tests => "disk-ufs.img",
        Root::Installed => "disk-installed.img",
        Root::Net => "disk-net.img",
        Root::Kyua => "disk-kyua.img",
        Root::Board => "disk-board.img",
        Root::Release => "disk-release.img",
    });
    fs::write(&path, &disk)?;
    Ok(path)
}

/// The test programs and their tools, onto a root's stage.
fn stage_tests(
    arch: Arch,
    root: Root,
    dir: &std::path::Path,
    name: &str,
    stage: &std::path::Path,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(stage.join(STATIC_TOOLS))?;
    if let Some(md) = crate::base::md_image(arch, &[])? {
        let tar = dir.join(format!("{name}-md.tar"));
        fs::write(&tar, md)?;
        util::run(
            std::process::Command::new("tar")
                .arg("-xf")
                .arg(&tar)
                .arg("-C")
                .arg(stage)
                .arg("usr/tests"),
        )?;
        fs::remove_file(&tar)?;
    }
    for (name, bin) in crate::base::static_tools(arch)? {
        fs::copy(&bin, stage.join(STATIC_TOOLS).join(name))?;
    }
    // FreeBSD's own tests of what has landed, from `tests.txz`, or all
    // of them.
    if root == Root::Kyua {
        util::run(
            std::process::Command::new("cp")
                .arg("-R")
                .arg(crate::base::tests(arch)?.join("usr/tests/."))
                .arg(stage.join("usr/tests")),
        )?;
    }
    for dir in FREEBSD_TESTS.iter().filter(|_| root != Root::Kyua) {
        let dst = stage.join(dir);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        util::run(
            std::process::Command::new("cp")
                .arg("-R")
                .arg(crate::base::tests(arch)?.join(dir))
                .arg(&dst),
        )?;
    }
    // The differential scenarios and their helpers.
    crate::diff::stage(arch, stage)?;
    // The user tests again, dynamically linked.
    let dynamic = stage.join(DYNAMIC_TESTS);
    fs::create_dir_all(&dynamic)?;
    for (name, bin) in crate::base::dynamic_user_tests(arch, &dir.join("user-dynamic"))? {
        fs::copy(&bin, dynamic.join(name))?;
    }
    {
        let shim = stage.join(STATIC_TOOLS).join("openssl");
        fs::write(&shim, OPENSSL_MD5)?;
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o555))?;
        let atf = stage.join(STATIC_TOOLS).join("run-atf");
        let dirs: Vec<String> = atf_only()
            .unwrap_or_else(|| FREEBSD_TESTS.iter().map(|d| (*d).to_owned()).collect())
            .iter()
            .map(|d| format!("/{d}"))
            .collect();
        // kyua's 300 seconds, unless `ABYSS_ATF_TIMEOUT` (while working
        // on a feature) says otherwise.
        let timeout = std::env::var("ABYSS_ATF_TIMEOUT")
            .ok()
            .filter(|t| t.parse::<u32>().is_ok())
            .unwrap_or_else(|| "300".into());
        fs::write(
            &atf,
            RUN_ATF
                .replace("@DIRS@", &dirs.join(" "))
                .replace("@TIMEOUT@", &timeout),
        )?;
        fs::set_permissions(&atf, fs::Permissions::from_mode(0o555))?;
    }
    util::run(
        std::process::Command::new("cp")
            .arg("-R")
            .arg(crate::base::pjdfstest_suite(arch)?)
            .arg(stage.join(PJDFSTEST)),
    )?;
    // What the root should hold, for its `mtree` to check.
    let tools = stage.join(STATIC_TOOLS);
    fs::copy(crate::base::spec(arch)?, tools.join("base.mtree"))?;
    fs::copy(crate::base::data_spec(arch)?, tools.join("base-data.mtree"))?;
    Ok(())
}

/// Appends to `spec` an entry, root's, for everything under `at` (within
/// `stage`) that `known` lacks.
fn add_spec(
    stage: &std::path::Path,
    at: &std::path::Path,
    known: &std::collections::HashSet<&str>,
    spec: &mut String,
) -> Result<()> {
    use std::fmt::Write as _;
    use std::os::unix::fs::PermissionsExt;
    let mut entries: Vec<_> = fs::read_dir(at)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for e in entries {
        let path = e.path();
        let rel = path.strip_prefix(stage).map_err(|e| e.to_string())?;
        let name = format!("./{}", rel.display());
        let meta = e.metadata()?;
        if !known.contains(name.as_str()) {
            let mode = meta.permissions().mode() & 0o7777;
            // `tests.txz` has symbolic links.
            let kind = if meta.is_dir() {
                "dir".to_owned()
            } else if meta.is_symlink() {
                let to = fs::read_link(&path)?;
                format!("link link={}", to.display())
            } else {
                "file".to_owned()
            };
            let _ = writeln!(
                spec,
                "{name} type={kind} mode={mode:o} uid=0 gid=0 flags=none"
            );
        }
        if meta.is_dir() {
            add_spec(stage, &path, known, spec)?;
        }
    }
    Ok(())
}

/// The byte range of the UFS2 partition on a disk image
/// [`build_ufs_root`] made.
pub(crate) fn ufs_partition(disk: &std::path::Path) -> Result<std::ops::Range<u64>> {
    let mut f = fs::File::open(disk)?;
    let mut head = vec![0u8; 34 * gpt::SECTOR];
    std::io::Read::read_exact(&mut f, &mut head)?;
    let h = gpt::PrimaryHeader::read(&head[gpt::SECTOR..2 * gpt::SECTOR])
        .map_err(|e| format!("GPT: {e:?}"))?;
    let at = usize::try_from(h.entries_lba).unwrap_or(0) * gpt::SECTOR;
    let len = h.entries_len;
    let table = gpt::Table::from_parts(&h, head.get(at..at + len).ok_or("GPT entries")?)
        .map_err(|e| format!("GPT: {e:?}"))?;
    let p = table
        .partitions()
        .find(|p| p.type_guid == gpt::types::FREEBSD_UFS)
        .ok_or("no freebsd-ufs partition")?;
    let sector = gpt::SECTOR as u64;
    Ok(p.first_lba * sector..(p.last_lba + 1) * sector)
}

/// Reads a file from the ESP of a disk image `build` made.
pub(crate) fn read_esp_file(disk: &std::path::Path, path: &str) -> Result<Vec<u8>> {
    let bytes = fs::read(disk).map_err(|e| format!("{}: {e}", disk.display()))?;
    let start = usize::try_from(ESP_FIRST_LBA).unwrap_or(0) * gpt::SECTOR;
    let esp = bytes
        .get(start..start + ESP_BYTES)
        .ok_or("disk image too small")?;
    let v = fat::Volume::open(esp).map_err(|e| format!("ESP: {e:?}"))?;
    v.read_file(path)
        .map_err(|e| format!("ESP {path}: {e:?}").into())
}

/// A GUID derived from a stable name, so rebuilt images are identical.
fn stable_guid(name: &str) -> guid::Guid {
    let mut bytes = [0u8; 16];
    for (salt, chunk) in (0u8..).zip(bytes.as_chunks_mut::<4>().0) {
        let mut c = crc::Crc32::new();
        c.update(name.as_bytes());
        c.update(&[salt]);
        *chunk = c.finish().to_le_bytes();
    }
    guid::Guid::v8_from_bytes(bytes)
}

fn make_disk(arch: Arch, contents: &Contents<'_>) -> Result<Vec<u8>> {
    let esp_sectors = (ESP_BYTES / gpt::SECTOR) as u64;
    let esp = gpt::PartitionSpec {
        type_guid: gpt::types::EFI_SYSTEM,
        unique_guid: stable_guid(&format!("abyss-{arch}-esp")),
        first_lba: ESP_FIRST_LBA,
        last_lba: ESP_FIRST_LBA + esp_sectors - 1,
        attributes: 0,
        name: contents.labels.0,
    };
    // The UFS2 root, 1 MiB-aligned after the ESP; the disk grows to fit
    // it and the backup table.
    let ufs_first = gpt::align_up(ESP_FIRST_LBA + esp_sectors, 2048);
    let ufs_part = contents.ufs.map(|u| gpt::PartitionSpec {
        type_guid: gpt::types::FREEBSD_UFS,
        unique_guid: stable_guid(&format!("abyss-{arch}-rootfs")),
        first_lba: ufs_first,
        last_lba: ufs_first + (u.len() / gpt::SECTOR) as u64 - 1,
        attributes: 0,
        name: contents.labels.1,
    });
    let bytes = match contents.ufs {
        Some(u) => (usize::try_from(ufs_first).unwrap_or(0) * gpt::SECTOR + u.len() + MIB)
            .next_multiple_of(MIB)
            .max(DISK_BYTES),
        None => DISK_BYTES,
    };
    let mut disk = vec![0u8; bytes];
    let parts: Vec<gpt::PartitionSpec<'_>> = core::iter::once(esp).chain(ufs_part).collect();
    gpt::write(
        &mut disk,
        stable_guid(&format!("abyss-{arch}-disk")),
        &parts,
    )
    .map_err(|e| format!("GPT: {e:?}"))?;
    if let Some(u) = contents.ufs {
        let at = usize::try_from(ufs_first).unwrap_or(0) * gpt::SECTOR;
        disk[at..at + u.len()].copy_from_slice(u);
    }

    let mut root = fat::Dir::new();
    let md = contents.md.map(|m| ("EFI/ABYSS/MD", m));
    let kernel = contents.kernel.map(|k| ("EFI/ABYSS/KERNEL", k));
    for (path, data) in [
        (arch.efi_boot_file(), contents.loader),
        ("EFI/ABYSS/CMDLINE", contents.cmdline.as_bytes()),
    ]
    .into_iter()
    .chain(kernel)
    .chain(md)
    {
        root.insert_file(path, data)
            .map_err(|e| format!("ESP tree ({path}): {e:?}"))?;
    }
    let opts = fat::FormatOptions {
        volume_id: crc::crc32(format!("abyss-{arch}-esp").as_bytes()),
        label: fat::VolumeLabel::new("ABYSS_ESP").map_err(|e| format!("{e:?}"))?,
        hidden_sectors: u32::try_from(ESP_FIRST_LBA).unwrap_or(0),
        timestamp: fat::Timestamp::EPOCH,
    };
    let start = usize::try_from(ESP_FIRST_LBA).unwrap_or(0) * gpt::SECTOR;
    let volume = &mut disk[start..start + ESP_BYTES];
    fat::format(volume, &opts, &root).map_err(|e| format!("FAT32: {e:?}"))?;

    // Read everything back through the parsers before handing it out.
    let table = gpt::Table::read(&disk).map_err(|e| format!("GPT read-back: {e:?}"))?;
    if table.partitions().count() != 1 + usize::from(contents.ufs.is_some()) {
        return Err("GPT read-back: wrong partition count".into());
    }
    let v = fat::Volume::open(&disk[start..start + ESP_BYTES])
        .map_err(|e| format!("FAT read-back: {e:?}"))?;
    for (path, data) in core::iter::once((arch.efi_boot_file(), contents.loader)).chain(kernel) {
        if v.read_file(path)
            .map_err(|e| format!("FAT read-back ({path}): {e:?}"))?
            != data
        {
            return Err(format!("FAT read-back: {path} contents differ").into());
        }
    }
    Ok(disk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_are_reproducible() {
        let contents = Contents {
            loader: b"MZ fake loader",
            kernel: Some(b"\x7fELF fake kernel"),
            cmdline: "kaslr=0",
            md: Some(b"ustar"),
            ufs: None,
            labels: ("efiboot0", "rootfs0"),
        };
        let a = make_disk(Arch::X86_64, &contents).unwrap();
        let b = make_disk(Arch::X86_64, &contents).unwrap();
        assert!(a == b);
        let c = make_disk(Arch::Aarch64, &contents).unwrap();
        assert!(a != c);
    }
}
