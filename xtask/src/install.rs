// SPDX-License-Identifier: BSD-2-Clause
//! `cargo xtask --remote install-test`: the commands docs/INSTALL.md marks
//! `sh install` put AbyssBSD on an empty disk (a file behind `md(4)`), and
//! that disk then boots, alone, in bhyve (x86_64) or QEMU (aarch64). The
//! guide's own text is what runs, so the two cannot drift apart.

use std::fs;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::arch::Arch;
use crate::cli::Args;
use crate::expect::Session;
use crate::qemu::{self, Vm, Vmm};
use crate::util::{self, Result};
use crate::{build, image, multiuser};

/// The empty disk's size, and the swap the test asks of the guide.
const DISK_BYTES: u64 = 8 << 30;
const SWAP: &str = "512m";
/// What the test types when `pw` asks for root's password.
const PASSWORD: &str = "install-test";

pub(crate) fn cmd(mut args: Args) -> Result<()> {
    let arch = Arch::one_from_args(&mut args)?;
    args.finish()?;
    if !cfg!(target_os = "freebsd") {
        return Err("install-test needs FreeBSD's disk tools: use --remote".into());
    }
    let vmm = match arch {
        Arch::X86_64 => Vmm::Bhyve,
        Arch::Aarch64 => Vmm::Qemu,
    };
    if qemu::skip_test("install-test", vmm, arch) {
        return Ok(());
    }
    let guide = fs::read_to_string(util::root().join("docs/INSTALL.md"))?;
    let steps = install_blocks(&guide)?;

    let opts = build::Options {
        release: true,
        ktest: false,
    };
    let img = {
        let _lock = image::lock()?;
        image::build_release_root(arch, opts, "boot_multicons=YES boot_serial=YES")?
    };
    let dir = util::root()
        .join("build")
        .join(arch.to_string())
        .join("install");
    fs::create_dir_all(&dir)?;
    let disk = dir.join("disk.img");
    let _ = fs::remove_file(&disk);
    fs::File::create(&disk)?.set_len(DISK_BYTES)?;

    {
        let md = Md::attach(&disk)?;
        let script = dir.join("install.sh");
        fs::write(
            &script,
            format!(
                "set -eux\nDISK={}\nIMAGE='{}'\nSWAPSIZE={SWAP}\n{}",
                md.name,
                img.display(),
                steps.join("")
            ),
        )?;
        // The guide's `pw -h 0` reads the password from standard input.
        let mut child = Command::new("doas")
            .arg("sh")
            .arg(&script)
            .stdin(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            writeln!(stdin, "{PASSWORD}")?;
        }
        let status = child.wait()?;
        if !status.success() {
            return Err(format!("the guide's install steps failed ({status})").into());
        }
    }

    boot(vmm, arch, &disk, &dir.join("boot.log"))?;

    // The disk the guest shut down: both file systems sound.
    let md = Md::attach(&disk)?;
    let root = doas(&["fsck_ffs", "-f", "-n", &format!("/dev/{}p3", md.name)])?;
    if root.contains("? no") {
        return Err(format!("fsck_ffs found damage:\n{root}").into());
    }
    let esp = doas(&["fsck_msdosfs", "-n", &format!("/dev/{}p1", md.name)])?;
    println!("{root}{esp}install-test {arch}: PASS");
    Ok(())
}

fn doas(args: &[&str]) -> Result<String> {
    util::output(Command::new("doas").args(args))
}

/// A file attached as a memory disk, detached on drop.
struct Md {
    name: String,
}

impl Md {
    fn attach(file: &std::path::Path) -> Result<Self> {
        let file = file.to_str().ok_or("a path that is not UTF-8")?;
        let name = doas(&["mdconfig", "-a", "-t", "vnode", "-f", file])?;
        let name = name.trim().to_owned();
        if !name.starts_with("md") {
            return Err(format!("mdconfig gave `{name}`").into());
        }
        Ok(Self { name })
    }
}

impl Drop for Md {
    fn drop(&mut self) {
        // The steps unmount themselves; this is for one that failed.
        let _ = doas(&["umount", "/mnt/abyss"]);
        if let Err(e) = doas(&["mdconfig", "-d", "-u", &self.name]) {
            eprintln!("xtask: {} left attached: {e}", self.name);
        }
    }
}

/// Boots the installed disk, logs in with the password set, and checks
/// what the guide promised.
fn boot(vmm: Vmm, arch: Arch, disk: &std::path::Path, log: &std::path::Path) -> Result<()> {
    let vm = Vm {
        nvme: true,
        smp: 4,
        mem: "2G".into(),
        ..Vm::new(vmm, arch, disk.to_path_buf())
    };
    let minute = Duration::from_secs(60);
    let mut s = Session::start(vm, log)?;
    s.expect("login: ", 10 * minute)?;
    s.send("root\n")?;
    s.expect("Password:", minute)?;
    s.send(&format!("{PASSWORD}\n"))?;
    s.expect(multiuser::ROOT_PROMPT, minute)?;
    for (command, answer) in [
        ("uname -v | cut -d' ' -f1\n", "\nAbyssBSD\r\n"),
        (
            "mount | grep -q ' on / .*journaled soft-updates' && echo suj-$((6*7))\n",
            "\nsuj-42\r\n",
        ),
        ("swapinfo | grep -c '^/dev/gpt/abyssswap '\n", "\n1\r\n"),
        (
            "service sshd status >/dev/null && echo sshd-$((6*7))\n",
            "\nsshd-42\r\n",
        ),
        // The root grew past the image into its partition.
        (
            "[ $(df -k / | awk 'NR == 2 { print $2 }') -gt 5000000 ] && echo grown-$((6*7))\n",
            "\ngrown-42\r\n",
        ),
    ] {
        s.send(command)?;
        s.expect(answer, minute)?;
    }
    s.send("shutdown -p now\n")?;
    if !s.finish(5 * minute)? {
        return Err("the installed system did not power off".into());
    }
    Ok(())
}

/// The text of every block marked `sh install`, in order. They run as
/// root on the build server, so a device they name must be the target disk
/// or the image's (or the swap label they write into `fstab`).
fn install_blocks(guide: &str) -> Result<Vec<String>> {
    let mut blocks = Vec::new();
    let mut open: Option<String> = None;
    for line in guide.lines() {
        match &mut open {
            None if line.trim() == "```sh install" => open = Some(String::new()),
            Some(_) if line.trim() == "```" => blocks.extend(open.take()),
            Some(block) => {
                for after in line.split("/dev/").skip(1) {
                    if !["${DISK}", "${md}", "gpt/abyssswap"]
                        .iter()
                        .any(|ok| after.starts_with(ok))
                    {
                        return Err(format!("an install step names another device: {line}").into());
                    }
                }
                block.push_str(line);
                block.push('\n');
            }
            None => {}
        }
    }
    if open.is_some() || blocks.is_empty() {
        return Err("docs/INSTALL.md: no `sh install` blocks, or one left open".into());
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::install_blocks;

    #[test]
    fn the_guides_steps() {
        let guide = std::fs::read_to_string(crate::util::root().join("docs/INSTALL.md")).unwrap();
        let steps = install_blocks(&guide).unwrap().join("");
        assert!(steps.starts_with("gpart create -s gpt $DISK\n"));
        assert!(steps.ends_with("umount /mnt/abyss\n"));
        // The step that destroys a table is the reader's, not the test's.
        assert!(!steps.contains("gpart destroy"));
    }

    #[test]
    fn another_disk_is_refused() {
        assert!(install_blocks("```sh install\ndd of=/dev/nda0\n```\n").is_err());
        assert!(install_blocks("```sh\ndd of=/dev/nda0\n```\n").is_err());
    }
}
