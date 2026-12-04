// SPDX-License-Identifier: BSD-2-Clause
//! `cargo xtask crash-test`: soft updates against real crashes (P5.7).
//!
//! Each round boots the shell image in QEMU with a UFS2 disk made by
//! FreeBSD's `newfs -U`, mounts it from `/rescue`, starts a workload of
//! creates, writes, links, renames, `fsync`s, and removals on it, and kills
//! QEMU at a random moment. FreeBSD's `fsck_ffs -p` must then repair the
//! image alone (preening a file system with soft updates fails on anything
//! soft updates should not leave), again until `fsck_ffs -f -n` finds
//! nothing. Every other round boots on the crashed image as it is, so
//! AbyssBSD mounts an unclean file system with soft updates (as FreeBSD
//! does, leaving fsck for later); the others boot on the repaired one.
//!
//! With `--journal` the disk has journaled soft updates (`newfs -j`), and
//! `fsck_ffs -p` must repair each crash from the journal alone (P11.4):
//! it says so, and `fsck_ffs -f -n` then finds only what a replay leaves
//! by design, which FreeBSD's own journals leave too (the totals in the
//! superblock, a block count, the two names of a directory caught in the
//! middle of a rename). Files the workload reported `fsync`ed must be
//! there, whole. Both directions are covered: the first round boots on a
//! file system FreeBSD's own kernel was writing when it was cut off (on
//! the build server, by a ZFS snapshot of the image under the memory
//! disk), and every other round on one AbyssBSD crashed on. The kernel
//! refuses those read-write until `fsck_ffs -p`, run from `/rescue` as
//! `rc` would, has replayed the journal.
//!
//! The fsck runs on the build server (or here, on FreeBSD).

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::arch::Arch;
use crate::cli::Args;
use crate::qemu::{Vm, Vmm};
use crate::util::{self, Result};
use crate::{build, image, remote};

/// The workload, at `/usr/tests/crash/work.sh` on the memory disk: three
/// loops over small trees, so names, blocks, and inodes are reused while
/// their old state is still on the way to the disk.
const WORKLOAD: &str = r#"for d in /dev/vtbd[0-9]; do mount -t ufs $d /mnt 2>/dev/null && break; done
[ -n "$(mount | sed -n '\, on /mnt ,p')" ] || { echo crash-test-no-mount; exit 1; }
cd /mnt || exit 1
mkdir -p w && cd w || exit 1
(
  i=0
  while :; do
    i=$((i+1)); d=d$((i%7))
    mkdir -p $d/s$((i%3))
    echo $i > $d/f$((i%13))
    dd if=/rescue/rescue of=$d/b$((i%5)) bs=8k count=$((i%23)) 2>/dev/null
    mv $d/f$((i%13)) $d/s$((i%3))/g$((i%11)) 2>/dev/null
    ln $d/s$((i%3))/g$((i%11)) h$((i%9)) 2>/dev/null
    rm -f $d/b$(((i+2)%5)) h$(((i+4)%9))
    [ $((i%19)) -eq 0 ] && rm -rf d$(((i+3)%7))
    [ $((i%29)) -eq 0 ] && mv d$((i%7)) d$(((i+1)%7))/m$((i%2)) 2>/dev/null
  done
) > /dev/null 2>&1 &
(
  j=0
  while :; do
    j=$((j+1))
    dd if=/rescue/rescue of=big$((j%3)) bs=64k count=$((j%40)) conv=fsync 2>/dev/null
    dd if=/dev/zero of=big$(((j+1)%3)) bs=4k count=1 seek=$((j%300)) conv=notrunc 2>/dev/null
    : > big$(((j+2)%3))
    mkdir -p t$((j%4)) && echo $j > t$((j%4))/x
    rm -rf t$(((j+2)%4))
  done
) > /dev/null 2>&1 &
(
  k=0
  while :; do
    k=$((k+1)); mkdir -p r
    for n in 1 2 3 4 5 6 7 8; do echo $k > r/n$n; done
    mv r r$((k%2)) 2>/dev/null || rm -rf r
    rm -rf r$(((k+1)%2))
  done
) > /dev/null 2>&1 &
echo crash-test-started
"#;

/// The start of the workload with a journal, in place of [`WORKLOAD`]'s
/// first two lines: an unclean file system is refused until `fsck_ffs -p`
/// has replayed its journal (a full check after it clears what the replay
/// leaves, so that rounds do not pile it up), and a fourth loop reports
/// each file it has `fsync`ed, and each it is about to remove.
const JOURNAL_START: &str = r#"for d in /dev/vtbd[0-9]; do
  mount -t ufs $d /mnt 2>/dev/null && break
  out=$(fsck_ffs -p $d 2>&1) || continue
  echo "$out"
  echo crash-test-replayed
  for n in 1 2 3 4; do
    fsck_ffs -p -f $d > /dev/null 2>&1
    out=$(fsck_ffs -f -n $d 2>&1)
    case "$out" in *'? no'*) ;; *) break ;; esac
  done
  mount -t ufs $d /mnt && break
done
[ -n "$(mount | sed -n '\, on /mnt ,p')" ] || { echo crash-test-no-mount; exit 1; }
rm -rf /mnt/w/keep
mkdir -p /mnt/w/keep
(
  n=0
  while :; do
    n=$((n+1))
    dd if=/rescue/rescue of=/mnt/w/keep/k$n bs=8k count=3 conv=fsync 2>/dev/null &&
      echo "crash-test-synced k$n ."
    [ $n -gt 40 ] && { echo "crash-test-gone k$((n-40)) ."; rm -f /mnt/w/keep/k$((n-40)); }
  done
) 2>/dev/null &
"#;

/// Bytes in each file the fourth loop writes.
const KEPT_SIZE: u64 = 3 * 8192;

/// Makes `abyss/crash-ufs.img` on the build server: a file system with
/// journaled soft updates that FreeBSD's kernel was writing (files,
/// links, renames of files, directories made and removed; no renames of
/// directories, after which FreeBSD 15.1's own `fsck_ffs` gives up on
/// FreeBSD's own journal with "Directory N name not found") when a ZFS
/// snapshot of the image's dataset cut it off. Says `stock-crash-none`
/// where the image is not on ZFS.
const STOCK_CRASH: &str = r#"set -e
cd $HOME/abyss
img=$HOME/abyss/crash-stock-live.img
out=$HOME/abyss/crash-ufs.img
ds=$(zfs list -H -o name $HOME/abyss 2>/dev/null) || { echo stock-crash-none; exit 0; }
mp=$(zfs list -H -o mountpoint $ds)
rm -f $img $out
truncate -s 64m $img
newfs -j $img > /dev/null 2>&1
u=$(doas -n mdconfig -a -t vnode -f $img)
mkdir -p crash-mnt
doas -n mount /dev/$u crash-mnt
doas -n sh -c "cd $HOME/abyss/crash-mnt && sh $HOME/abyss/crash-stock-work.sh $HOME/abyss/crash-pids"
sleep 5
doas -n zfs snapshot $ds@abyss-crash-$$
cp $mp/.zfs/snapshot/abyss-crash-$$/${img#$mp/} $out
doas -n zfs destroy $ds@abyss-crash-$$
doas -n kill $(cat crash-pids) 2>/dev/null || true
sleep 1
doas -n umount -f crash-mnt
doas -n mdconfig -d -u $u
rm -f $img crash-pids
echo stock-crash-made
"#;

/// What FreeBSD runs on the file system [`STOCK_CRASH`] cuts off.
const STOCK_WORK: &str = r#"mkdir -p w && cd w || exit 1
(
  i=0
  while :; do
    i=$((i+1)); d=d$((i%7))
    mkdir -p $d/s$((i%3))
    echo $i > $d/f$((i%13))
    dd if=/rescue/rescue of=$d/b$((i%5)) bs=8k count=$((i%23)) 2>/dev/null
    mv $d/f$((i%13)) $d/s$((i%3))/g$((i%11)) 2>/dev/null
    ln $d/s$((i%3))/g$((i%11)) h$((i%9)) 2>/dev/null
    rm -f $d/b$(((i+2)%5)) h$(((i+4)%9))
  done
) > /dev/null 2>&1 &
echo $! > $1
(
  j=0
  while :; do
    j=$((j+1))
    dd if=/rescue/rescue of=big$((j%3)) bs=64k count=$((j%40)) conv=fsync 2>/dev/null
    dd if=/dev/zero of=big$(((j+1)%3)) bs=4k count=1 seek=$((j%300)) conv=notrunc 2>/dev/null
    : > big$(((j+2)%3))
    mkdir -p t$((j%4)) && echo $j > t$((j%4))/x
    rm -rf t$(((j+2)%4))
  done
) > /dev/null 2>&1 &
echo $! >> $1
"#;

/// `cargo xtask crash-test [--rounds N] [--arch A] [--seed S] [--journal]
/// [--debug]`.
pub(crate) fn cmd(mut args: Args) -> Result<()> {
    let rounds: u32 = args
        .take_value("--rounds")?
        .map_or(Ok(10), |v| v.parse())
        .map_err(|_| "--rounds wants a number")?;
    let arch = args
        .take_value("--arch")?
        .map_or(Ok(Arch::X86_64), |a| Arch::parse(&a))?;
    let mut seed: u64 = args
        .take_value("--seed")?
        .map_or(Ok(1), |v| v.parse())
        .map_err(|_| "--seed wants a number")?;
    let release = !args.take_flag("--debug");
    let journal = args.take_flag("--journal");
    args.finish()?;
    if crate::qemu::skip_test("crash-test", Vmm::Qemu, arch) {
        return Ok(());
    }
    let script = util::root().join("build").join("crash-work.sh");
    std::fs::create_dir_all(script.parent().ok_or("no build directory")?)?;
    if journal {
        // Its own way to the mount, then the same loops.
        let loops = WORKLOAD
            .split_once("cd /mnt || exit 1\n")
            .ok_or("the workload has no start")?
            .1;
        std::fs::write(
            &script,
            format!("{JOURNAL_START}cd /mnt || exit 1\n{loops}"),
        )?;
    } else {
        std::fs::write(&script, WORKLOAD)?;
    }
    let disk = image::build_with(
        arch,
        build::Options {
            release,
            ktest: false,
        },
        "abyss.verifier=1",
        &[("usr/tests/crash/work.sh", &script)],
    )?;
    let dir = disk.parent().ok_or("no build directory")?.to_path_buf();
    let boot = dir.join("disk-crash.img");
    let crash = dir.join("crash-ufs.img");
    let checked = dir.join("crash-ufs-checked.img");
    // What each round boots on, kept to compare a failing one with.
    let start = dir.join("crash-ufs-start.img");
    let stock = if journal {
        stock_crash(&dir, &crash)?
    } else {
        newfs_soft(&crash)?;
        false
    };
    if stock {
        println!("crash-test: the first boot is on a file system FreeBSD crashed on");
    }
    let mut kinds: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for round in 1..=rounds {
        std::fs::copy(&disk, &boot)?;
        std::fs::copy(&crash, &start)?;
        // Up to 15 seconds of workload, decided here.
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let after = Duration::from_millis(500 + seed % 15_000);
        let log = dir.join(format!("crash-{round}.log"));
        let vm = Vm {
            smp: 4,
            extra_disk: Some(crash.clone()),
            ..Vm::new(Vmm::Qemu, arch, boot.clone())
        };
        let mut session = crate::expect::Session::start(vm, &log)?;
        let started = (|| -> Result<()> {
            session.expect("# ", Duration::from_secs(240))?;
            session.send("sh /usr/tests/crash/work.sh\n")?;
            session.expect("crash-test-started", Duration::from_secs(30))
        })();
        if let Err(e) = started {
            session.kill();
            return Err(format!("round {round}: {e}; log in {}", log.display()).into());
        }
        std::thread::sleep(after);
        session.kill();
        // A boot on the crashed image mounted it unclean, as FreeBSD does:
        // at once without a journal, and with one after `fsck_ffs -p`
        // replayed it (unless it was set aside for want of room).
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let unclean = (round > 1 && round % 2 == 1) || (round == 1 && stock);
        let replayed = text.contains("read-write mount denied")
            && text.contains("SU+J Recovering")
            && text.contains("crash-test-replayed");
        let mounted = if journal {
            replayed || text.contains("was not properly dismounted")
        } else {
            text.contains("was not properly dismounted")
        };
        if unclean && !mounted {
            return Err(
                format!("round {round}: no unclean mount; log in {}", log.display()).into(),
            );
        }
        if round == 1 && stock && !replayed {
            return Err(format!(
                "round {round}: FreeBSD's journal was not replayed; log in {}",
                log.display()
            )
            .into());
        }
        // Check a copy; the next round boots on it or on the crashed image.
        std::fs::copy(&crash, &checked)?;
        let found = if journal {
            replay(&checked, &kept(&text))
        } else {
            preen(&checked)
        };
        let found = found.map_err(|e| {
            format!(
                "round {round} ({after:?} in): {e}; image in {}",
                crash.display()
            )
        })?;
        for k in &found {
            *kinds.entry(k.clone()).or_default() += 1;
        }
        println!(
            "crash-test round {round}: killed {:.1} s in, preened ({} kinds of repair){}",
            after.as_secs_f64(),
            found.len(),
            if round % 2 == 0 {
                "; next boot unclean"
            } else {
                ""
            }
        );
        if round % 2 == 1 {
            std::fs::copy(&checked, &crash)?;
        }
    }
    println!("crash-test: {rounds} rounds preened; fsck repaired:");
    for (k, n) in &kinds {
        println!("  {n:4} {k}");
    }
    Ok(())
}

/// Makes `img` a 64 MiB UFS2 file system with soft updates (`newfs -U`),
/// here on FreeBSD, else on the build server.
fn newfs_soft(img: &Path) -> Result<()> {
    if cfg!(target_os = "freebsd") {
        std::fs::File::create(img)?.set_len(64 << 20)?;
        return util::run(
            Command::new("newfs")
                .arg("-U")
                .arg(img)
                .stdout(std::process::Stdio::null()),
        );
    }
    let remote_img = "abyss/crash-ufs.img";
    util::run(&mut remote::ssh(&format!(
        "rm -f {remote_img} && truncate -s 64m {remote_img} && newfs -U {remote_img} > /dev/null"
    )))?;
    remote::scp_from(remote_img, img)
}

/// Makes `img` a file system with journaled soft updates that FreeBSD
/// crashed on ([`STOCK_CRASH`]), on the build server; where that cannot
/// be (no ZFS under it), one `newfs -j` just made. Returns whether
/// FreeBSD crashed on it.
fn stock_crash(dir: &Path, img: &Path) -> Result<bool> {
    let remote_img = "abyss/crash-ufs.img";
    if cfg!(target_os = "freebsd") {
        std::fs::File::create(img)?.set_len(64 << 20)?;
        util::run(
            Command::new("newfs")
                .arg("-j")
                .arg(img)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )?;
        return Ok(false);
    }
    for (name, text) in [
        ("crash-stock.sh", STOCK_CRASH),
        ("crash-stock-work.sh", STOCK_WORK),
    ] {
        let local = dir.join(name);
        std::fs::write(&local, text)?;
        remote::scp_to(&local, &format!("abyss/{name}"))?;
    }
    let out = remote::ssh("sh abyss/crash-stock.sh 2>&1").output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let made = text.contains("stock-crash-made");
    if !made {
        if !text.contains("stock-crash-none") {
            return Err(format!("no file system FreeBSD crashed on:\n{text}").into());
        }
        util::run(&mut remote::ssh(&format!(
            "rm -f {remote_img} && truncate -s 64m {remote_img} && \
             newfs -j $HOME/{remote_img} > /dev/null 2>&1"
        )))?;
    }
    remote::scp_from(remote_img, img)?;
    Ok(made)
}

/// The files the workload's fourth loop reported `fsync`ed and has not
/// said it would remove, from the serial log (whole lines only: the kill
/// may cut the last).
fn kept(log: &str) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for l in log.lines() {
        let mut words = l.split_whitespace();
        let (Some(what), Some(name), Some("."), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            continue;
        };
        match what {
            "crash-test-synced" => {
                names.insert(name.to_string());
            }
            "crash-test-gone" => {
                names.remove(name);
            }
            _ => {}
        }
    }
    names.into_iter().collect()
}

/// What a replay of the journal leaves for a full check to find, by
/// design (`lib/fs/ufs`'s `fsck_replays` has the reasons; FreeBSD's own
/// journals leave the same): `asked` is the line before a question,
/// `two_names` whether the listing has a directory with two names (whose
/// `..` then disagrees with the name `fsck_ffs` would rather remove),
/// `cut` whether it has a file with blocks past its size (which pass 5
/// then finds in the maps and not in its own), and `unfollowed` whether
/// the replay left an indirect block unfollowed (a fault in stock
/// `fsck_ffs`'s `blk_isfree` that leaves a freed file's blocks
/// allocated). The full preen that follows refuses anything soft updates
/// should not leave.
fn replay_leaves(asked: &str, two_names: bool, cut: bool, unfollowed: bool) -> bool {
    asked.contains("IS AN EXTRANEOUS HARD LINK TO DIRECTORY")
        || (two_names && asked.starts_with("CURRENTLY POINTS TO I="))
        || asked.starts_with("PARTIALLY TRUNCATED INODE I=")
        || ((cut || unfollowed) && asked == "BLK(S) MISSING IN BIT MAPS")
        || asked.starts_with("INCORRECT BLOCK COUNT I=")
        || asked == "FREE BLK COUNT(S) WRONG IN SUPERBLK"
        || asked == "SUMMARY INFORMATION BAD"
        || (asked.starts_with("INODE ") && asked.contains("BEYOND END OF ALLOCATED FILE"))
}

/// `fsck_ffs -p` repairs the image from its journal, `fsck_ffs -f -n`
/// then finds nothing but what a replay leaves, and the files `kept` are
/// there with all their bytes. A journal set aside for want of room (the
/// superblock says there is none) is preened in full instead. The image
/// ends fully repaired; returns how it was.
fn replay(img: &Path, kept: &[String]) -> std::result::Result<Vec<String>, String> {
    let remote_img = "abyss/crash-check.img";
    if !cfg!(target_os = "freebsd") {
        remote::scp_to(img, remote_img).map_err(|e| e.to_string())?;
    }
    // `-d`: the replay says what it skips.
    let (ok, debug) = on_freebsd(img, "doas -n fsck_ffs -p -d $dev").map_err(|e| e.to_string())?;
    let unfollowed = debug.contains(" is not indir.");
    // Its own report, without the record by record account.
    let text: String = debug
        .lines()
        .filter(|l| l.starts_with("**") || l.contains("SU+J") || l.contains("journal"))
        .flat_map(|l| [l, "\n"])
        .collect();
    if !ok {
        return Err(format!("fsck_ffs -p failed:\n{text}"));
    }
    let mut kinds = Vec::new();
    if text.contains("SU+J Recovering") {
        if text.contains("Skipping journal") || !text.contains("FILE SYSTEM MARKED CLEAN") {
            return Err(format!("the journal was not used:\n{text}"));
        }
        kinds.push("journal replayed".to_string());
        let (_, listing) =
            on_freebsd(img, "doas -n fsck_ffs -f -n $dev").map_err(|e| e.to_string())?;
        let mut asked = "";
        let two_names = listing.contains("IS AN EXTRANEOUS HARD LINK TO DIRECTORY");
        let cut = listing.contains("PARTIALLY TRUNCATED INODE I=");
        for l in listing.lines() {
            if l.ends_with("? no")
                && !l.starts_with("CONTINUE")
                && !replay_leaves(asked, two_names, cut, unfollowed)
            {
                return Err(format!(
                    "after the journal's replay:\n{text}\na full check finds:\n{listing}"
                ));
            }
            if !l.trim().is_empty() {
                asked = l;
            }
        }
    } else {
        kinds.push("journal set aside: full check".to_string());
    }
    // Each group's count of directories as the replay left it: a wrong
    // one is among the summary lines let by above.
    let replayed = directories(img)?;
    // The files reported written are there, as FreeBSD's kernel sees them.
    let (mounted, listing) = on_freebsd(
        img,
        "mkdir -p $HOME/abyss/crash-look && doas -n mount -o ro $dev $HOME/abyss/crash-look && \
         { ls -l $HOME/abyss/crash-look/w/keep; \
         doas -n find $HOME/abyss/crash-look | sort | uniq -d | sed 's/^/name twice: /'; \
         doas -n umount $HOME/abyss/crash-look; }",
    )
    .map_err(|e| e.to_string())?;
    if !mounted && listing.lines().any(|l| l.starts_with("mount: ")) {
        return Err(format!(
            "FreeBSD does not mount the replayed file system (groups' directories \
             {replayed}):\n{text}\n{listing}"
        ));
    }
    // A directory with a name twice passes `fsck_ffs`, and nothing that
    // follows copes with it.
    if listing.lines().any(|l| l.starts_with("name twice: ")) {
        return Err(format!(
            "after the replay a directory has a name twice:\n{text}\n{listing}"
        ));
    }
    for name in kept {
        let size = listing.lines().find_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.last() == Some(&name.as_str())).then(|| w.get(4).and_then(|n| n.parse::<u64>().ok()))
        });
        if size != Some(Some(KEPT_SIZE)) {
            return Err(format!(
                "{name} was reported fsynced and is not there whole ({size:?}):\n{text}\n{listing}"
            ));
        }
    }
    if !kept.is_empty() {
        kinds.push("fsynced files found".to_string());
    }
    // What the replay leaves goes, for the next round: all of it, or
    // that round is judged on this one's leavings.
    preen_clean(img).map_err(|e| format!("preening after the replay failed:\n{text}\n{e}"))?;
    let right = directories(img)?;
    if replayed != right {
        return Err(format!(
            "after the replay the groups count {replayed} directories, after a full check \
             {right}:\n{text}"
        ));
    }
    if !cfg!(target_os = "freebsd") {
        remote::scp_from(remote_img, img).map_err(|e| e.to_string())?;
    }
    Ok(kinds)
}

/// Each cylinder group's count of directories, in order, as `dumpfs`
/// reads it.
fn directories(img: &Path) -> std::result::Result<String, String> {
    let (ok, text) = on_freebsd(
        img,
        "doas -n dumpfs $dev | \
         awk '/^cg /{g=1} g && $1==\"nbfree\"{printf \"%s \", $4; g=0}'",
    )
    .map_err(|e| e.to_string())?;
    if !ok || text.trim().is_empty() {
        return Err(format!("dumpfs:\n{text}"));
    }
    Ok(text.trim().to_string())
}

/// Runs `script` (with the image's memory disk as `$dev`) where FreeBSD's
/// tools are; returns its output and whether it succeeded.
fn on_freebsd(img: &Path, script: &str) -> Result<(bool, String)> {
    let wrapped = |path: &str| {
        format!(
            "u=$(doas -n mdconfig -a -t vnode -f {path}) || exit 99; dev=/dev/$u; \
             ( {script} ); r=$?; doas -n mdconfig -d -u $u; exit $r"
        )
    };
    let out = if cfg!(target_os = "freebsd") {
        Command::new("sh")
            .arg("-c")
            .arg(wrapped(&img.display().to_string()))
            .output()?
    } else {
        remote::ssh(&wrapped("abyss/crash-check.img")).output()?
    };
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    Ok((out.status.success(), text))
}

/// [`preen_clean`] of `img`, taken to FreeBSD and back.
fn preen(img: &Path) -> std::result::Result<Vec<String>, String> {
    let remote_img = "abyss/crash-check.img";
    if !cfg!(target_os = "freebsd") {
        remote::scp_to(img, remote_img).map_err(|e| e.to_string())?;
    }
    let kinds = preen_clean(img)?;
    if !cfg!(target_os = "freebsd") {
        remote::scp_from(remote_img, img).map_err(|e| e.to_string())?;
    }
    Ok(kinds)
}

/// `fsck_ffs -p` until `fsck_ffs -f -n` is clean (a directory cleared
/// leaves what was in it to the next run), where [`on_freebsd`] finds the
/// image; each preen must succeed. Returns the kinds of repair made.
fn preen_clean(img: &Path) -> std::result::Result<Vec<String>, String> {
    let mut kinds = std::collections::BTreeSet::new();
    let mut log = String::new();
    for _ in 0..4 {
        let (ok, text) =
            on_freebsd(img, "doas -n fsck_ffs -p -f $dev").map_err(|e| e.to_string())?;
        log += &text;
        if !ok {
            return Err(format!("fsck_ffs -p failed:\n{log}"));
        }
        kinds.extend(repairs(&text));
        let (_, listing) =
            on_freebsd(img, "doas -n fsck_ffs -f -n $dev").map_err(|e| e.to_string())?;
        if !listing
            .lines()
            .any(|l| l.ends_with("? no") && !l.starts_with("CONTINUE"))
        {
            return Ok(kinds.into_iter().collect());
        }
        log += &listing;
    }
    Err(format!("preening never finished:\n{log}"))
}

/// What a preen's output says it repaired: "/dev/mdN: WHAT I=..", maybe
/// details on later lines, then "(DONE)".
fn repairs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut what = String::new();
    for l in text.lines() {
        let l = l.split_once(": ").map_or(l, |(_, r)| r);
        let mut words: Vec<&str> = l.split_whitespace().collect();
        if words.first() == Some(&"INODE") {
            words.drain(..2.min(words.len()));
        }
        let lead: Vec<&str> = words
            .iter()
            .copied()
            .take_while(|t| {
                !t.contains('=')
                    && !t.starts_with(['(', '/'])
                    && !t.starts_with(|c: char| c.is_ascii_digit())
            })
            .collect();
        if !lead.is_empty() {
            what = lead.join(" ");
        }
        if let Some((_, done)) = l.rsplit_once('(') {
            let done = done.trim_end_matches(')');
            if !done.is_empty() && done.chars().all(|c| c.is_ascii_uppercase()) {
                out.push(format!("{what} ({done})"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_are_named() {
        let text = "/dev/md0: LINK COUNT DIR I=3  OWNER=root MODE=40775\n\
                    /dev/md0: SIZE=512 MTIME=Oct  9 03:53 2025  COUNT 6 SHOULD BE 5 (ADJUSTED)\n\
                    /dev/md0: UNREF FILE I=7  OWNER=x MODE=100644\n\
                    /dev/md0: SIZE=0 MTIME=Oct  9 03:53 2025 \n (CLEARED)\n\
                    /dev/md0: INODE 13: FILE SIZE 556333 BEYOND END OF ALLOCATED FILE, SIZE SHOULD BE 0 (ADJUSTED)\n\
                    /dev/md0: FREE BLK COUNT(S) WRONG IN SUPERBLK (SALVAGED)\n\
                    /dev/md0: 506 files, 1003 used, 14748 free (20 frags, 1841 blocks, 0.1% fragmentation)\n";
        assert_eq!(
            repairs(text),
            [
                "LINK COUNT DIR (ADJUSTED)",
                "UNREF FILE (CLEARED)",
                "FILE SIZE (ADJUSTED)",
                "FREE BLK COUNT(S) WRONG IN SUPERBLK (SALVAGED)",
            ]
        );
    }
}
