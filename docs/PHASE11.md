# Phase 11: self-hosting and hardening (v1.0)

- **Closed 2026-12-08** on `dc057fd` ([ADR-0034](adr/0034-v1-closed.md)). This file is the plan as
  it was carried out.
- Status: the owner ruled on 2026-11-30
  ([ADR-0031](adr/0031-self-hosting-toolchain-rustup.md),
  [ADR-0032](adr/0032-v1-scope-and-performance.md)); §2 records the rulings.
- Baseline: Phase 10 closed on the kernel of `feb26ffe` ([ROADMAP.md](ROADMAP.md)). The phase
  starts from `main` at `2d288046`, which adds the source reorganisation
  ([ADR-0029](adr/0029-source-layout-by-taxonomy.md)) and later work. **That tree has had no kyua
  run and no X870E run;** the numbers below are `feb26ffe`'s.
- Phase 11's exit is v1.0: the [success criteria](VISION.md#success-criteria-for-day-1-v10).
  This plan works back from those. ROADMAP's earlier list of Phase 11 bullets differed from them:
  it had work they do not need, lacked work they do, and listed some work already done.

## 1. Where the criteria stand

| # | Criterion | Now | Left |
|---|---|---|---|
| C1 | Boots on QEMU, bhyve, a physical AMD64 and a physical ARM64 machine | Met (P8-P10) | Kept at exit except physical ARM64, not booted at P11.10 (out of scope) |
| C2 | `base.txz` multi-user from UFS2 on NVMe, ESP as msdosfs | Met | The damage found on the X870E's ESP is explained and fixed ([ROADMAP.md](ROADMAP.md), P10's carried item): a second mount, now refused, and a firmware that refuses some large writes, which the loader now avoids. The Orange Pi still has the old loader |
| C3 | `sshd` reachable, `pkg install` works | Met in QEMU and bhyve (the networked boot cases install a package) | Confirmed on the X870E at P11.10; the board not run (out of scope) |
| C4 | AbyssBSD builds itself, with the pinned toolchain from `rustup-init` (§2) | Built and rebuilt on amd64 in bhyve (P11.1, P11.2, and again at P11.10); arm64 and the board are out of scope (2026-12-06) | Nothing |
| C5 | At least 90% of FreeBSD's kyua suite for supported subsystems, **every failure triaged** | **Met (P11.6, 2026-12-03):** 98.6% (amd64) and 99.1% (arm64) of FreeBSD's passes in supported subsystems, no unlisted failure | P11.6 |
| C6 | No known memory-safety bugs; all `unsafe` documented **and reviewed** | **Met (P11.5, 2026-12-02).** Documented: Clippy denies an `unsafe` block without `SAFETY:`. Reviewed: every file with `unsafe` code (203) has a section in [UNSAFE-REVIEW.md](UNSAFE-REVIEW.md) and a digest in `docs/unsafe-review.tsv`; `cargo xtask check` fails when a file's `unsafe` code no longer matches its digest. The review found 20 defects, all fixed; the known-defect list ([HARDENING.md](HARDENING.md) §5) has no open memory-safety item | P11.5 |
| C7 | Every component within 2% of FreeBSD, in bhyve and on both machines, no exceptions | **Met in bhyve and on the X870E** (P11.10, 2026-12-08). The Orange Pi last gated at P9 | The board, out of scope |

**Owner's rulings (2026-12-06):** the X870E `syscall.getpid` timing is accepted. P11.8 and every run on the Orange Pi are out of scope.

**Owed from P10:**
- X870E `syscall` (1.040) and `p3`: [ADR-0028](adr/0028-x870e-p10-exit-syscall-and-p3.md) accepts
  both for P10's exit only. `p3` names its NVMe disk `nda0`, fixed in the source. It only reads, but on this machine the name is not the second NVMe. The name should be a parameter.
- bhyve `wakeup` follows which of two levels stock's `p99` takes, so its pass is weak evidence.
- bhyve `p2` passed on its second run; `tlb` is noisy on both systems.

### Already done, though ROADMAP listed it

- **SMEP and SMAP** (amd64) and **PAN** (arm64) are turned on.
- **KASLR:** the kernel is a static PIE and the loader applies a random slide.
- **Kernel W^X:** the kernel's own page tables are W^X.
- **CPPC and ACPI thermal zones** (P8.4).

P11.5 owes these tests that would fail if one were turned off, not new code.

## 2. Rulings (the owner, 2026-11-30)

### R1. The self-hosting toolchain: `rustup-init`, then the pinned toolchain (option A)

[ADR-0031](adr/0031-self-hosting-toolchain-rustup.md). Why a choice was needed:

FreeBSD 15.1's `rust` package (quarterly, 2026-11-30) is **1.98.1**; the tree pins **1.99.0**. On
both architectures it carries the standard library for its host and `wasm32` only, so **none of
`x86_64-unknown-none`, `aarch64-unknown-none-softfloat`, or the two UEFI targets**. It does carry
the library sources, but building them needs `-Zbuild-std`, which
[ADR-0003](adr/0003-stable-rust-builtin-targets.md) rules out. No FreeBSD package with those
targets turned up in a search of the amd64 repository.

| Option | For | Against |
|---|---|---|
| **A. FreeBSD's `rustup-init` package, then the pinned upstream toolchain** | Exactly the toolchain both build hosts use today (BUILD-AND-TEST.md). Rust's 1.99.0 manifest lists `rustc` and `cargo` for both `x86_64-` and `aarch64-unknown-freebsd`, and all four targets. No ADR-0003 change | VISION's wording changes. The toolchain is downloaded from rust-lang.org, not FreeBSD. Not yet run on AbyssBSD, or on stock arm64 FreeBSD |
| B. Our own package of `lang/rust` with the four targets | Built from FreeBSD's port | We maintain a package and rebuild Rust for each version. Not tried |
| C. FreeBSD's `rustc` with upstream's `rust-std` unpacked beside it | Small | The versions differ today, and `rustc` is not expected to load libraries from another build even of the same version (not tested) |
| D. `-Zbuild-std` for the self-hosted build only | Uses the package as it is | Needs a nightly feature on a stable compiler; supersedes ADR-0003 |
| E. FreeBSD's `rust-nightly` package with `-Zbuild-std` | FreeBSD packages alone, nearest C4's wording. The arm64 package (1.100.0, 2026-09-20) carries the library sources | A nightly compiler, not the pinned version, and a nightly feature; supersedes ADR-0003. Its standard libraries are for the host and `wasm32` only. Not tried |

**Ruled: A.** C4 is reworded. FreeBSD's `rust` package should still work as an application: it
should build and run host programs.

### R2. v1.0's scope: as below

[ADR-0032](adr/0032-v1-scope-and-performance.md).

| Item | Ruled | Why |
|---|---|---|
| Self-hosting | **In** | C4 |
| Kernel text dumps (ADR-0030) | **Out** | No criterion needs it, and the session that designed it may be building it in its own bug hunt. P11 does not build it; P11.3 only keeps room for its device |
| Swap, page queues, out-of-memory handling | **In** | Not named by a criterion, but there is no swap at all: a build that outgrows RAM fails. `swapon`'s kyua cases fail |
| SU+J and the unclean-boot path | **In** | VISION goal 4. A stock install's UFS has SU+J, and today our mount turns the journal off |
| Speculation mitigations to FreeBSD's defaults | **In** | None found in the kernel. What stock turns on for these CPUs is not yet read, and may be little. C7 wants the same security posture on both sides |
| `unsafe` review, known-bug list | **In** | C6 |
| kyua triage | **In** | C5 |
| CPU idle states (`_CST`, `_LPI`, the broadcast timer) | **Out** | No criterion needs them. Idle CPUs already wait in `MWAIT` or `WFI` |
| x86 IOMMU and interrupt remapping | **Out** | FreeBSD amd64 leaves DMAR off by default |
| SMMUv2 (SC8280XP) | **Out** | Not a v1.0 machine |
| HWP (Intel) | **Out** | Neither reference machine is Intel |
| SCMI clients over PCC | **Out** | No v1.0 need found |
| Suspend and resume, runtime PM, hotplug | **Out** | Stretch or desktop work |
| Hybrid-core scheduler tuning, lock contention pass | **Only where a gate fails** | C7 asks for parity |
| Loader stack canaries; arm64 PAC and BTI | **Out if stable Rust cannot** | The compiler flags we know for them are nightly (check at P11.5); ADR-0003. Recorded as deviations |
| Installed manuals (MANUALS.md D1-D2) | **Out**; the three documents in P11.9 are in | MANUALS.md says D1 starts at the latest with P11's documentation item, so this moves it |

"Out" is listed in ROADMAP under the later milestones, with each design document's "P11" tag still
to be updated (§5).

### R3. Performance: full compliance, no exceptions

v1.0 exits only with **every component within 1.02 of FreeBSD** on all three platforms. P10's
relaxations were for its gate; this is the gate they put the work off to.
- X870E `syscall` must pass: find why a boot takes the slower level, and fix it.
- X870E `p3` must be made safe to run there (reads only, the disk chosen by serial number, never
  the Fedora or data disks), and pass.
- bhyve `wakeup`: learn why stock has two levels, so that a pass means something. Any change to a
  benchmark or the bound needs its own ruling; none is assumed.

## 3. Milestones

Each ends with its own targeted tests. Full CI, kyua, and the performance gates run at the phase's
exit, not at each milestone. Both architectures build at every step. QEMU and bhyve come first;
hardware follows when a milestone says so.

### P11.0 Groundwork (done 2026-11-30)
- The `p11` branch, from `main` at `2d288046`. Still unmerged then, and touching Phase 11's areas
  or neighbors: `gctl-mbr`, `geom-nest-fix`, `usb-order`, `fix-layers-busy`, and the `amd-*`
  branches. See what each needs before editing the same code.
- The rulings are in ADR-0031, ADR-0032, VISION and ROADMAP, and the design documents' deferrals
  past v1.0 are retagged.
- **The system call table** was generated from `../freebsd-src`, 16.0-CURRENT, and nothing
  checked it (the build server has no list to read). It is now generated from FreeBSD 15.1's
  list, kept in `tools/syscallgen/freebsd-15.1.0/`, and the unit tier checks it. **The old table
  was a hole in capability mode:** 16 allows `ptrace` there behind a check of its own, which we
  lack, so a sandboxed process could attach to any process it could debug. Fixed on this branch;
  `main` and the Phase 10 kernel have the old table.
- **A second bug, found by the server's shell case:** `jail_set` could lose concurrent changes to
  a jail's `env` or `meta`. Fixed.
- After the directory moves, an incremental build may fail to link with "undefined hidden
  symbol" (reported); delete `target/*/*/debug/incremental`.
- **Exit, met:** both architectures build; the unit and boot tiers pass in the worktree on the
  build host without FreeBSD (before the two fixes); after them, the unit tier, the `x86_64` and
  `aarch64` boot cases that run the fixed tests, and, on the build server,
  `x86_64-multiuser` and `x86_64-bhyve` (with the first fix) and `x86_64-shell` (with both).

### P11.1 Self-hosting spike (amd64, bhyve)
The best bug finder in the phase, so it comes first. Its first half uses FreeBSD's own package.
- First write down what "builds itself" covers: the `xtask` commands (at least `build`, `image`,
  `check`, and `test --tier unit`) and what each needs beside Cargo: base tools such as `makefs`
  and `newfs_msdos`, and what `build/dist` holds.
- Install FreeBSD's `rust` package on AbyssBSD. Build and run a host program, then as much of the
  tree's host-only code as 1.98.1 accepts. No crates are fetched: every dependency is in the tree.
- With R1's toolchain (`pkg install rustup-init`): `cargo xtask test --tier unit`, then `cargo xtask build --arch all`.
- Run every step on stock 15.1 in the same VM shape too. It is the oracle, and it gives the peak
  memory, disk space, and time a build needs.
- Fix what AbyssBSD gets wrong, each with a test. List what is missing.
- **Exit:** AbyssBSD builds both architectures' loader and kernel in a guest with RAM enough not
  to need swap. The list of defects found is in this document.

**Status, 2026-11-30** (bhyve, 8 CPUs, 16 GiB, 32 GiB root, a release kernel of `p11`):
- FreeBSD's `rust` package (1.98.1) installs, and a threaded program built with it runs.
- `pkg install rustup-init` and the pinned 1.99.0 with its targets install and run.
- **`cargo xtask build --arch all` passes** (179 s). `cargo xtask check` passes.
- **`cargo xtask test --tier unit` fails.** The linker is killed by `SIGBUS`; two `rustc`
  die when the kernel cannot write the signal's frame (seen as `SIGILL`).

**With the two fixes below, all three pass on AbyssBSD in one boot**, keeping the build tree
between them: `build --arch all` (2 min 47 s), `test --tier unit` (8 min 10 s; 284 test groups,
`fsck_ffs` crash tests included, with the `doas` package they use) and `check` (2 min). The
three wrote 25 GiB for a 16 GiB build tree; no process died and nothing panicked. Four page
daemon shortfalls were counted in `check`, with 891 MiB left free at its end.

Found and **fixed** (`p11`):
- **A page written through a shared mapping was never clean again** (since P5.3, so in the Phase
  10 kernel). Nothing takes a mapping's write permission back, so such a page was held dirty, and
  nothing let it go when the mapping did. After a linker wrote through a mapping and exited, each
  `sync` wrote the file again, and its pages could not be reclaimed: about 1.96 TB written in 68
  minutes onto 25 GB of data, a `sync` of over ten minutes, and `SIGBUS` once memory was full of
  them. Now an object's pages are let go when its last writable shared mapping goes; regular
  files' mappings had not been counted, and are. A 2 GiB mapped write: 40,960 MiB to the disk
  before, 2,048 after.
- **`md(4)` never filled the pages a read gave it** (since P5.9, so in the Phase 10 kernel): a
  file read from disk on a UFS on a memory disk held stale memory. `tests/user/mapremount.c`
  holds this and the fix above; the boot tier's shell case on the build server runs it.
- **Soft updates lost what waited in a directory block that moved** (since P5.7, so in the Phase
  10 kernel). Where the block had been was found only if its own pointer was still on its way to
  the disk; otherwise the pending entries stayed under the old address, never written again.
  They were held for good, so a file renamed over stayed allocated with no name, and in the new
  block they were not held back, so an entry could reach the disk before its inode. Seen as
  `soft dependencies left` through shutdown, and three unreferenced files on a filesystem
  marked `clean=1`. The kernel also marked it clean with dependencies left; now it does not, as
  FreeBSD. After both: the same three commands logged it once, during the build, naming files
  then being written; none at shutdown, then `clean=1` and a clean `fsck_ffs -n` on a disk
  repaired just before, so nothing it named was left at the end. The unit tier took 2 min 35 s
  (the times above are from before this fix). `lib/fs/ufs`'s soft tests and
  `tests/user/dirmove.c` hold it; the latter failed on the kernel without the fix. No test
  holds the clean flag's change.

- **Write-back asked the heap for buffers that grew with the work** (two panics, seen during
  the runs above). A large request needs contiguous pages, and one over 16 MiB always fails.
  `take_dirty` listed all of a file's dirty pages at 16 bytes each, so more than 4 GiB dirty in
  one file panicked at its next write-back, however much memory was free: a 4,300 MiB mapped
  write in a 16 GiB guest, about 15.6 GiB free before it, gave `memory allocation of 17612800 bytes failed`, from
  `start_sync` under `sync(2)`. The other, 4 MiB for UFS's list of in-core inodes, needed memory
  too short or too fragmented. UFS's `sync` also held every file through the whole pass, so
  none of their clean pages could be reclaimed meanwhile. Now a file's dirty pages are taken
  256 at a time, ending on a block; a run is copied only if there is room (else it goes page by
  page); `truncate` zeroes with no list; UFS walks its in-core inodes a piece at a time, holding
  only that piece; and the buffer cache keeps its working sets in trees and collects finished
  writes every 256. Taking pieces alone was wrong: a second `sync` of a file took the next piece
  while the first filled holes, they allocated in turns, and a later rewrite of 1,000 MiB took
  14,663 and 17,111 writes, against 8,004 to 8,006 after one `sync` on that kernel (found in the guest before the commit). So a `sync` walking
  a file keeps what it has not reached, and later write-backs pass over it. They do not wait:
  out of space, the first itself comes back into write-back (`flush_frees`). After: 8,021 and
  8,022 writes, with one `sync` or two on that kernel; and the 4,300 MiB write with two overlapping `sync`s passes,
  every page right as stock FreeBSD reads it, and `fsck_ffs -n` clean. Held by
  `sys/vm/src/object/tests.rs` (request sizes, through `tools/allocwatch`, and overlapping
  walks) and tests in `sys/bufcache` and `lib/base/intmap`. With it, the same three commands pass
  again in one boot, in the same times (unit tier 286 groups), with nothing logged, `clean=1`
  and a clean `fsck_ffs -n`.

- **`fsync` returned before the data was on the disk when it overlapped a `sync`, and a crash
  then lost it** (since the write-back began, so in the Phase 10 kernel; reproduced 2026-12-01 on
  both kernels): a 1,000 MiB file written through a mapping, a `sync` started, `fsync` called
  0.3 s later. It returned at once, with 115 to 120 MB of 2.0 GiB on the disk (alone, it takes
  5.4 s and waits for all of it). With the machine stopped as `fsync` returned, 931 to 948 MiB
  of the file read back as zeros on stock FreeBSD (0 alone). FreeBSD's `fsync` waits for the
  vnode lock, so it cannot return first. Now `fsync` and `msync` (`Object::sync_waiting`) write
  what they can, then wait for every older walk to end; `sync(2)`, the throttle and write-back
  out of space do not wait (a walk that runs out of space comes back into write-back, so waiting
  there would wait for itself). The same test: `fsync` took 4.7 s, with 2,048,652 of 2,048,664
  KiB on the disk, and the machine stopped as it returned lost 0 of 1,000 MiB. Host test
  `a_walk_is_under_way_until_its_writes_are_done`; the guest reproducer is `fsyncrace.c` with
  `pagecheck.c`.

**Stock FreeBSD 15.1 as the oracle** (the same guest shape, 8 CPUs, 16 GiB, 32 GiB root with a
1 GiB swap partition, the same tree, `rustup-init` and 1.99.0, `doas` for the crash tests; stock run
2026-12-01):

| Step | Stock 15.1 | AbyssBSD |
|---|---|---|
| `build --arch all` | 2 min 57 s, 16 min 49 s user | 2 min 52 s, 16 min 5 s user |
| `test --tier unit` | 2 min 31 s, 286 groups ok | 2 min 31 s, 286 groups ok |
| `check` | 2 min 8 s | 2 min 2 s |
| Written to the disk, all three | 22.9 GB | 25.1 GB |
| Free memory after `check`; page daemon shortfalls | 810 MiB; 17 | 936 MiB; 2 |
| Build tree after | 16 GiB | 16 GiB |

(AbyssBSD's figures are from its last full run, on the write-back fix, before the `fsync` change
and the merge of main; they are not rerun.) Both pass, neither logs a problem, and AbyssBSD writes about 10% more
to the disk. Neither needed swap. P11.1's exit is met on amd64.

Open:
- **A `sync` that overlaps another does not wait for what the other has yet to write** (as
  before, when the first took the whole list). It logs `soft dependencies left` naming what is
  being written: three rounds of two overlapping `sync`s logged 2, 1 and 1 on the kernel before
  this fix and on the one after.
- From reading the code: a page written again while a write-back writes it can be taken by a
  second one, and the first's older copy can land last (it copies before the pager locks the
  inode). Not reproduced.
- Requests that still grow with the machine on the write-back path, all far under 16 MiB but
  with no way to fail softly: an `IntMap` shard's slot array as it grows, and one piece of the
  in-core inode table, collected from a shard. By estimate, at most 512 KiB and about 130 KiB
  on the X870E. With no memory at all, a small request still panics, where FreeBSD's `M_WAITOK`
  sleeps. Other paths and file systems are not audited.
- A page allocation fails (`SIGBUS`) when nothing is clean, where FreeBSD waits for write-back
  (P11.3).
- While a file stays mapped writable, each write-back writes its written pages again
  (compat-deviations); FreeBSD write-protects what it cleans.
- A sparse file written through a mapping goes to the disk twice (4,097 MiB for 2 GiB): holes
  are filled a page at a time.
- `minherit(INHERIT_COPY)` on a shared writable file mapping, then `fork`: the parent's entry
  stays counted but releases its count from its shadow object, so the file's written pages stay
  dirty. No data is lost.
- `/usr/bin/time -l` reports a maximum resident size of 0; `procstat -kk 0` fails;
  `security.bsd.stack_guard_page` (which Rust's library reads) and `security.mac` are missing.

### P11.2 A self-built system boots (amd64)
- `cargo xtask image` runs on AbyssBSD (`makefs`, `newfs_msdos`).
- Install the self-built loader and kernel on the guest's own ESP and root, and reboot into them.
- Do it twice over: the self-built system builds the next one.
- `cargo xtask check` passes on AbyssBSD.
- **Exit:** stage 2 boots and passes the unit tier. A scripted boot case or `xtask` command does
  the whole cycle.

**Status, 2026-12-01** (the guest of P11.1, a kernel built on the server as stage 1):
- Stage 2, built on AbyssBSD with `cargo xtask build --arch x86_64 --release` in 3 min 51 s, was
  installed on the guest's own ESP (`/boot/efi/EFI/BOOT/BOOTX64.EFI`) and root
  (`/boot/kernel/kernel`), and booted (`xtask image` was not needed: the loader and kernel are
  copied, as the guest's ESP and root exist).
- Running on stage 2: stage 3's build (3 min 55 s), `test --tier unit` (1 min 30 s, 286 groups
  ok) and `check` (1 min 35 s) pass. **The stage 3 kernel is byte for byte stage 2's.** The
  loaders differ in 4 bytes of the PE header (a stamp), so the loader is not reproducible.
- `dmesg` has no `panic`, signal or signal-frame lines. It logs six `soft dependencies left`
  (the open overlapping-`sync` item below, while files were being written); the disk ends
  `clean=1` and `fsck_ffs -n` is clean.
- `tests/selfhost/cycle.sh` is the cycle as a script (the guest and its restart are given to
  it); `tests/selfhost/stage.sh` is what runs in the guest. Run as one script on the same guest
  (stage 2 built, installed on the ESP and root, rebooted, then stage 3 built, `test --tier unit`
  with 286 groups ok, and `check`): all pass, the stage 3 kernel is again stage 2's, no `panic`
  or signal lines and no `soft dependencies left` this time; the disk ends `clean=1`. (The unit
  tier took 37 s because the guest kept the debug build from the run before.)
- `cargo xtask image --arch x86_64 --release` (the memory-disk image, with `newfs_msdos`) runs on
  AbyssBSD in 1.8 s. The UFS-root images (`--root installed`) stop at `yacc` on
  `../freebsd-src/usr.bin/find/getdate.y`: they build FreeBSD's own test programs, so they need
  FreeBSD's source tree beside ours. Left: put that tree on the guest, or leave the images to the
  server; and the loader's stamp (4 bytes of the PE header differ between builds).

### P11.3 Swap and memory pressure
- First an audit against `sys/vm/vm_pageout.c`, `swap_pager.c`, and `vm_swapout`, written down:
  today the page daemon frees only clean file pages, and there are no inactive or laundry queues.
- Then: page queues, laundry, the swap pager on a GPT `freebsd-swap` partition, `swapon`,
  `swapoff`, `swapctl`, `vm.swap_info`, `RLIMIT_SWAP`, swap-backed `tmpfs` and `md`, and
  FreeBSD's out-of-memory kill.
- Dump devices (not this phase's work, and its owner may be building it): kernel text dumps ([DUMP.md](DUMP.md),
  [ADR-0030](adr/0030-kernel-text-dumps.md)) are accepted and not built, and their partition is
  also of type `freebsd-swap`. Ask what it has built before adding a swap device, so that the two
  agree.
- Tests: a pattern check of anonymous memory pushed through swap on both architectures; allocation
  past RAM plus swap kills as FreeBSD kills, with no hang; kyua `sbin/swapon` and `sys/vm`;
  `fsck_ffs` clean afterwards.
- **Disk rule:** on the machines, swap goes only on a partition of AbyssBSD's own disk, chosen by
  serial number. The X870E's other disks stay read-only: HARDWARE.md says "until P11", and this
  plan keeps them so through v1.0.
- **Exit:** P11.1's build completes in a guest too small to hold it in RAM, if stock 15.1 completes
  it there.
- **Status (2026-12-02):** steps 1-7 of [SWAP.md](SWAP.md) are built and committed on `p11` (referenced
  bits and ageing, mapped clean file pages, laundry, swap pager with `swapon`/`swapoff`/`vm.swap_info`,
  the out-of-memory kill, swap-backed `tmpfs`, a kernel zone, and a `kmem` arena for large heap blocks).
  **The exit is met on x86_64 bhyve:** in a 2 GiB guest with a 4 GiB swap disk, `build --arch all` (3 min 16 s),
  the unit tier (3 min 48 s, 286 groups) and `check` (2 min 13 s) pass; stock 15.1 takes 8 min 40 s for the three.
  SWAP.md §5 and §6 record what the runs found (file data lost by a big write, a killed process waiting forever,
  writers giving up early, a page left marked as paging, large heap blocks needing pages in a row). The boot cases `x86_64` (ktest), `x86_64-lowmem`, `x86_64-shell` and `x86_64-bhyve-shell` pass on it. kyua `sys/vm` and
  `sbin/swapon` (2026-12-02, amd64 bhyve): 28 of the 33 cases FreeBSD passes; the four `geli` swap cases wait
  for GELI (M-Z) and `mlock__superpage_fault` skips for want of superpages, all listed in
  `tests/kyua/known-failures.txt`. The run turned up, and this tree fixes: `mprotect` failing over a hole
  (libc's executable-stack request), a writable shared mapping of a read-only `/dev/zero`, `swapon`'s error for a
  device under a page, `hw.pagesizes` and `security.bsd.map_at_zero` missing, and a stale mapping left when a
  write copies a page into a shadow two processes share (`vm_fault_cow`'s `pmap_remove_all`). Arm's boot tier, on again
  with QEMU 11.1.3, passes on this tree (2026-12-02; the 2 GiB build was not run there). Not done: `RLIMIT_SWAP`, `md(4)` swap, swapping of shared memory,
  protection from the kill, Arm's referenced bit.

### P11.4 SU+J and unclean boot
- Audit `ffs_softdep.c`'s journal against `lib/fs/ufs` and the kernel's soft updates first. FreeBSD's
  kernel writes the journal and its `fsck_ffs` replays it, so stock `fsck_ffs` is the judge.
- Keep `FS_SUJ`, write journal records with FreeBSD's ordering, and boot an unclean SU+J root as
  FreeBSD does (`fsck -p` from `rc`).
- Tests: host tests of the record formats against file systems stock made and replayed; crash
  injection (cut the VM mid-write, many seeds), then stock `fsck_ffs -p`, then `-f -n` finds
  nothing and data that was `fsync`ed is there. Both directions: AbyssBSD recovers a file system
  stock crashed on.
- **Exit:** a stock-installed SU+J root keeps its journal under AbyssBSD, and the crash set passes
  on both architectures.
- **Status (2026-12-02): done.** `lib/fs/ufs/src/journal.rs` writes the journal; VFS.md §10.3 says how, and
  where it differs from FreeBSD's kernel. Its tests read segments FreeBSD 15.1 wrote
  (`tests/corpus/freebsd/sujournal`). The host crash tests make journaled file systems too, and stock
  `fsck_ffs -p` replays every crash image. `cargo xtask crash-test --journal` passes on both architectures
  (x86_64 eight rounds, Arm six): the first boot is on a file system stock FreeBSD crashed on, which the guest's
  own `fsck_ffs -p` replays; every other round's image is replayed by the guest at its next boot. The self-hosting
  root, given a journal by stock `tunefs -j enable`, mounts as `journaled soft-updates`, and after the guest
  was killed mid-workload `rc`'s `fsck -p` replayed the journal at boot ("SU+J Recovering", marked clean), the
  `fsync`ed files whole, a full `fsck_ffs -f -n` from the server finding nothing after a clean shutdown.
  What a full check still finds after a replay is listed with the tests (`fsck_replays` in `soft_tests.rs`,
  `replay_leaves` in `xtask/src/crash.rs`): stock's own journals leave the same. One defect of stock's turned
  up: FreeBSD 15.1's `fsck_ffs -p` gives up ("Directory N name not found") on journals its own kernel wrote
  across renames of directories, so the stock-crashed workload has none. Left for the P11 exit: the long
  runs (many seeds, the full boot tier, kyua).

### P11.5 Hardening and the `unsafe` review
- **Prove what exists:** tests that fail without SMEP, SMAP or PAN; a ktest that walks the kernel
  page tables and finds no page both writable and executable, the direct map included; KASLR gives
  different slides, and a list of what shows kernel addresses to unprivileged programs, compared
  with FreeBSD's.
- **Mitigations:** read stock's defaults on each gating machine and guest (sysctls and
  boot messages; do not assume them). Implement what stock applies there, with FreeBSD's tunables
  and sysctls. Do this before any final performance baseline.
- **Canaries, PAC, BTI:** a short check of what stable 1.99 can do; implement or record.
- **`unsafe` review:** by crate, largest risk first (user memory, DMA, page tables, interrupt and
  lock internals). The record says, per module: who or what reviewed it, at which commit, what
  invariant each cluster relies on, and what was found. Define a check that flags modules whose
  `unsafe` changed since their review.
- **Known-bug list:** every open crash, hang, corruption, or leak, each fixed or shown not to be a
  memory-safety bug. Seeds (confirm each is still open): the panthor shutdown leak, the arm64
  `virtio` reset external abort and the NVMe controller-fatal boot failure (each seen once), and
  the board's occasional failure to return from a reboot.
- **Exit:** the review record covers every module with `unsafe`, and the bug list has no open
  memory-safety item.

**Done 2026-12-02.** [HARDENING.md](HARDENING.md) has the tests, the list of kernel addresses, the
mitigations read from stock (only the return stack buffer flush applies on the reference
machines, and is implemented), the finding on canaries and pointer authentication (not in stable
1.99), and the known defects. [UNSAFE-REVIEW.md](UNSAFE-REVIEW.md) is the review's record;
`cargo xtask unsafe-review` is the check. Stock's mitigations were read on all three machines
(the build server and the X870E directly, the Orange Pi from its 2026-11-09 capture). Seven
review passes, each by an agent that had not written what it read. The two interfaces that
lent a slice over a page others can change are closed in the types (2026-12-03: pages are
reached by address, and `sendfile` sends a copy); the two rules the types do not carry are
checked (the count of user mappings per frame in test kernels, the policy rule for
`sched::Current`). The `panthor` fix for a detach with a file of its render node open has a test on a test
bus, and was run on the Orange Pi on 2026-12-03, when the board came back (detached with an
idle file open and under a rendering program: no grant left; the board's `sysctl`s read again,
unchanged). The board run found that the review's fix to `sky1_pd`'s firmware call refused the
board's real window; fixed. Left for the P11 exit: the phase's long suites, among them the
`sendfile` benchmarks with the copy.

### P11.6 kyua

**Status (2026-12-03): met.** On both architectures no unlisted failure. amd64 (bhyve): 8,099
of FreeBSD 15.1's 8,218 passes in supported subsystems (98.6%), the four areas 98.6% to 99.6%.
arm64 (the Orange Pi 6 Plus, against its FreeBSD 16-CURRENT running the same test programs):
7,468 of 7,539 (99.1%), the four areas 98.5% to 99.6%, with no panic in the run. The unsupported
parts of the suite (`tests/kyua/unsupported.txt`) hold 620 and 600 of FreeBSD's passes. The
comparison now counts a case FreeBSD passes that has no result here as a failure (`absent`).

- Run the suite again first. Until the `md(4)` fix (P11.1), a file read from disk on a UFS on a
  memory disk held stale memory, so earlier failures that used one may have changed (the
  `makefs`, `growfs` and `mdconfig` tests are the likely ones).
- Write down the "supported subsystems": the definition C5 depends on. It is a ruling: an
  unsupported subsystem is one VISION or compat-deviations already excludes.
- List in bulk, with reasons, what only needs a reason. Of the 708 on `feb26ffe`: 423 need
  `/dev/auditpipe` (security audit), about 100 need GEOM classes we do not have, about a dozen
  need ZFS, and about 20 netgraph. Confirm each group before listing it.
- That leaves roughly 140 to work one by one; the largest groups are netlink (26), `makefs` (35),
  and `sys/file` (19). `swapon` goes with P11.3.
- Also triage the `broken` results, and run the suite on arm64 (the board).
- **Exit:** both architectures have no unlisted failure, and at least 90% of FreeBSD's passes in
  supported subsystems.

### P11.7 Performance
After P11.3-P11.5, which all change what is measured.
**Status (2026-12-05): under way, not met.** Bhyve and the X870E pass every component run
(baselines below; X870E `p3` and `p11` since); the Orange Pi (out of scope) and R3's items remain.

**Status on 2026-12-03:**

- Bhyve, first runs (`adb9dc3f`, three runs each): every component of `p2` to `p7` within the
  bound except `sendfile` (1.291, from P11.5's copy) and `dma` (1.194, from P11.5's heap buffers
  of several ranges).
- `dma.map`: fixed (`171f7120`). `p3` at `0f8dfeb8`: every component passes, `dma` 0.941.
- `sendfile`: file pages are lent again, reached by address and each under a hold of its own
  (`171f7120`; [UNSAFE-REVIEW.md](UNSAFE-REVIEW.md), the eighth review). Kernel TLS stayed at
  1.47: each record's two heap blocks of over 16 KiB were mapped and unmapped, which they have
  been since `67480980`. `kmem` now keeps freed blocks of up to 64 KiB (`0f8dfeb8`; the ninth
  review).
- `sendfile.ktls` has a wide range on both systems. AbyssBSD at `0f8dfeb8`: 1,609 to 2,321 ns over
  nine boots (before the change, 2,284 to 2,448 over six); stock, 1,609 to 1,838. The component
  was 1.097 in one three-run measurement and 0.947 in the next, on one binary. The 1,614 ns of
  `0f8dfeb8`'s commit message is the low end, not the usual value. With hits and misses counted,
  runs at 1,612 and 1,866 ns both served all but some 80 of over 130,000 such blocks from the
  kept ones; the 2,300 ns runs were not counted, and their cause is not known.
- At `0f8dfeb8`: `tcp` 0.848, `udp` 0.924, `fs.ufs` 0.750, `fs.tmpfs` 0.879. `fs.tmpfs.create`
  takes about 1,200 or 1,670 ns depending on the build, including builds that differ only in code
  that never ran; not chased, as the component passes either way.
- kyua for `sys/kern/ktls_test`, `sys/kern/sendfile_test`, `sys/vm` and `sys/fs/tmpfs`: no
  unlisted failure.
- The P11 suite is built (`--suite p11`; [tests/perf/README.md](../tests/perf/README.md#suite-p11)).
  First numbers, one run each, AbyssBSD's time over stock's:

  | Component | Ratio | Benchmarks |
  |---|---|---|
  | `build` | 1.019, pass | clean 1.011 (486 s), incremental 1.026 (438 s) |
  | `kbuild` | 0.975, pass | toolchain 0.954 (71 s), kernel 0.997 (240 s) |
  | `fs.suj` | 2.196, **fail** | create 10.8, parallel create 32.9, rename 11.2, parallel rename 6.9; unlink, parallel unlink, `fsync`, remove 0.39 to 0.62; extract 0.95 |
  | `swap` | 2.237, **fail** | in (sequential) 21.8; out 0.97; random 0.53 |

  `fs.suj`'s creates and renames are not yet audited.
- `swap` passes, 0.884, since 2026-12-03 (one run): in (sequential) 1.856 (6.2 µs a page against
  3.3; it was 75.9), out 0.640, random 0.581. A fault on a swapped page now reads its neighbours
  as FreeBSD does, a page read back keeps its swap slot until written, and the page daemon no
  longer walks a whole object for each batch it takes ([SWAP.md](SWAP.md#5-progress)). kyua
  `sys/vm`, `sbin/swapon`, `sys/fs/tmpfs` and `sys/kern`: no unlisted failure but one timing case,
  since listed.
- `fs.suj` passes, 0.753 (one run): create 1.035 (was 10.8), rename 0.909 (11.2), parallel
  rename 0.600 (6.9), parallel create 2.72 (32.9). A rename's held slot was counted free by the
  directory's index, so each insert that met one scanned the whole directory. The index now
  leaves held slots out. After the crash fixes below it is 0.816 (one run, `fbc37dd1`):
  create 1.463, parallel create 2.87, rename 0.955, parallel rename 0.673. FreeBSD's create was
  itself 20% faster than in the run before. On AbyssBSD's side create, parallel create and
  parallel rename were 12 to 16% slower, rename, unlink and parallel unlink 6 to 7%: probably
  the cost of the added ordering, unconfirmed on one run.
- `build` and `kbuild` again after those fixes (`95459240`, 2026-12-04, one run): `build` 1.016,
  pass (clean 1.009, 503 s against 498; incremental 1.022, 446 s against 436); `kbuild` 0.974,
  pass (toolchain 0.960, 71 s; kernel 0.990, 239 s). Both systems build the tree about 3% slower
  than at `5ee19b50` (FreeBSD's clean build 480 s then).
- Found by the crash tests on the way:
  - A directory moved could lose its old name before its `..` reached the disk, which the replay
    does not repair. Fixed: the old name waits for `..`.
  - Stock `fsck_ffs` can leave the blocks under a freed indirect block allocated: `blk_isfree`
    (`sbin/fsck_ffs/suj.c`) hands `ffs_isblock` a fragment's number where it takes a block's.
    The tests accept that where the replay says it did not follow an indirect block.
  - A replay could leave a group's count of directories wrong, below nothing at worst, which
    FreeBSD refuses to mount. Two causes, both fixed. A freed inode number was taken as the
    other kind (directory or not) before its group on the disk had it free: it is now held
    until then. And every "look at this inode" record named the same offset, so `fsck_ffs`
    merged a later one into an earlier one's place and judged an inode used three times by the
    second use: it could free an `fsync`ed file. Each such record now has an offset of its own.
    The tests and `crash-test` now compare each group's count after the replay with a full
    check's.
  - A directory could end up unreferenced, with another named and emptied. The old name of a
    rename is held on the disk until the new one is there, and a new entry of the old name could
    get there first: after a crash the directory had the name twice, which `fsck_ffs` accepts,
    and the next mount's lookups and removals then picked either. A name whose removal is held
    is now made again in that same slot, so the disk has it once; changes of one directory
    chunk that wait only on each other go out in one write, and `fsync` follows the changes
    under an entry. `crash-test` fails on a name twice after a replay.
  - `crash-test --journal` preened only once after a replay, in the guest and out, so a round
    could boot on, and be judged by, what the last one left. Both now preen until a full check
    is clean. With these, seeds 21 and 31 pass 8 rounds.
  - An `fsync`ed file could be lost with the new directory it was in: `fsync` did not write
    the entry naming that directory in its parent, as FreeBSD's `softdep_fsync` does. It now
    writes the new names all the way up.
  - Seed 3429 of `crashes_with_a_small_journal_are_repaired` (`UFS_SOFT_SEEDS=40
    UFS_SOFT_CRASHES=15`; `UFS_SOFT_SEED=3429` runs it alone) lost a directory, which the group
    directory count fix ended. It then left two blocks allocated and unreferenced: an indirect
    block had been freed with what was under it and written over before the group said so. With a
    journal an indirect block is now freed only after the groups of what is under it are
    written, as FreeBSD's `indir_trunc` does.
  - A moved directory could be found after a crash under its old name with `..` naming a new
    parent that was gone (`BAD INODE NUMBER FOR '..'`, seeds 5, 7 and 11): the new parent was
    removed, or never named on the disk, while the old name was still there. `..` now waits for
    the names above the new parent, and removing a directory waits for the old names held around
    it.
  - An `fsync`ed file could be lost when its name made its directory grow within the space the
    directory had: nothing wrote the new size. The change above brought it out in every journal
    seed (`k41`, the first name of `keep`'s second chunk).
  - With these, the host small-journal crash test (five seeds a case), `crash-test` seed 11 and
    `crash-test --journal` seeds 3, 5, 7, 11, 13, 21 and 31 pass 8 rounds. Crash seeds depend
    on timing (5, 7 and 11 also passed before the `..` fix): what shows each fix is its host
    test, which failed before it.
- **X870E `syscall`, under way (2026-12-04, pinned at 3000 MHz).** ADR-0028's picture of one
  level per boot is wrong. Neither the loader's slide nor the kernel's physical base moves
  `getpid` (12 boots, 12 slides, one base). Both systems have two states, about 6 ns apart, that
  belong to a core (both its threads) and change over time. In the slow one, a user `ret` after a
  `syscall` made in another page, which is libc's stub, is followed by a 4 KiB instruction page
  walk for each user code page used (stock, `hwpmc`). Calls and returns made before the `syscall`
  cost nothing. Jumps in place of the calls cost little, though on AbyssBSD's slow cores they too
  rose, by about 4 ns. `HLT` can return a core to the fast state; under `MWAIT` idle, which AbyssBSD
  uses from the start, a slow core mostly stays slow.
  - **One setter found and removed (`0661658d`).** One pass through the copy routine that opens
    user access (`abyss_user_copy_smap`), even of zero bytes between kernel addresses, made a
    core slow, where the routine shared a 4 KiB page with the entry `LSTAR` named, as link order
    had it. In test kernels: byte-identical copies of the routine elsewhere did not do it (six
    places, 330 trials each, the original flipping 330 of 330 in the same kernel); the original
    with `LSTAR` on a copy of the entry elsewhere did not; and that pair of copies, on a page of
    their own, did it again (300 of 300). The routine without `stac` and `clac`, and the
    one-word load that opens user access on the same page, did not. Not separated: sharing the
    page from lying near (the pair kept the routine 169 bytes after the entry's start);
    nor is the mechanism known. The routines now have pages of their own.
  - **With it removed,** a test kernel booted under `HLT` idle and then switched to `MWAIT` kept
    all 12 cores fast, none of 28 kinds of kernel work (system calls, faults, `fork`, `exec`,
    signals, switches between processes, another core's unmapping) made one slow, and the gate's
    `getpid` on CPU 2 took 60.2 to 60.4 ns, against 66.7 to 67.4 unfixed and stock's 63.9 to 64.7.
  - **The gate is not yet passed.** Booted as shipped, into `MWAIT`, the fixed kernel still had
    slow cores, mostly among the first four, and `getpid` on CPU 2 took 66.6 to 67.7 ns in one
    boot. It is not one event that happens only during boot: cores changed state after startup
    had finished, and some were slow at the first look, 2 s into the startup scripts.
  - **What is left belongs to a core and an entry address together.** A test kernel could point
    `LSTAR` at copies of the entry on other pages. On a stuck core (usually both its threads, not
    always), the usual
    entry read 65 to 67 ns and a copy 60.2, in the same second, alternating without fail; once a
    CPU was the reverse, a copy slow and the usual entry fast. Over four boots, two snapshots of
    all 24 CPUs each, the usual entry was slow (64 ns or more) on 1 to 7 CPUs and two copies,
    which carried no other traffic, on none (in other runs a copy was slow too, twice on CPU 0). Several levels show, not two (about 60, 62 to 64,
    66 to 67, and 73 or more).
  - Halting one thread does not clear it; halting both threads of the core at once does, as does
    putting every idle CPU to `HLT` for a moment. (One halt did clear what the copy routine set.)
    Seen to turn slow while running: CPU 0 during a file write and `fsync`, and CPU 2 during a
    `/dev/random` read, each with the work bound to CPU 16; and, through one of the unused
    copies only, CPU 20 across ten seconds of timer wakeups. With every core cleared before
    each step, eight kinds of work on each of two CPUs made none slow.
  - A kernel that takes every `syscall` on a page holding only the entry, from boot, had fewer
    slow cores, not none: of the twelve first threads, one, none, none, one or two, and one in
    five `MWAIT` boots, against one to four in four boots of the committed layout. `getpid` on
    CPU 2 read 59.5 to 66.4 ns (three runs a boot) against stock's 63.9 to 64.7. Not committed.
  - So no placement of the entry tried keeps every core fast; which core loses varies by boot.
  - **The mechanism: branch predictor state.** The indirect branch prediction barrier (`IBPB`,
    a write of 1 to MSR `0x49`) clears it, and so far only that and halting both threads do.
    On AbyssBSD it cured each of four stuck cores tried (four boots; one at the 77 ns level),
    after, on those cores, as many as six other operations had changed nothing: `invlpg` and
    `clflush` of the entry's page, a CR3 reload, a CR4.PGE toggle, `wbinvd`, `cpuid`. On stock
    FreeBSD it cured each of four slow cores it was written on (`cpuctl`; three boots), and a
    slow core left alone stayed slow until its own turn.
    Every timing there rewrote `LSTAR` and stuck cores stayed stuck, so writing a register is
    not what cures; stock had no such control. One thread's barrier clears both threads (below).
  - Counted per `syscall` through the usual and a copied entry, on the same stuck core, there
    are three shapes: 16 to 19 cycles more with two 4 KiB instruction page walks (the two user
    code pages); 12 cycles more with no walk (one core); and, at the 77 ns level, 47 more with
    one walk and one more mispredicted branch. Counted mispredicts are otherwise equal, so which
    predictor structure holds the state, and why it leads to walks, is not known.
  - Stock's gate CPU is not exempt: in one of the barrier boots stock's CPU 2 read 70 ns until
    the barrier.
  - Measured on AbyssBSD, four boots. **Sibling:** a barrier on either thread cleared both, on
    nine of nine slow cores: three with the other thread idle, three with it spinning in user
    mode, three with it making `getpid` calls. Moving between the threads, or the same load
    without the barrier, cleared none. (One boot's first pass is left out: it fell in a period when
    every CPU was slow, below.)
  - **Cost** (three boots, in core cycles): a system call that issues the barrier and nothing
    else, repeated, takes 2,127 cycles, against 222 for the same call doing nothing: about
    1,900 cycles, or 0.64 µs at 3000 MHz, relearning of that test path included. The `getpid`
    calls that follow lose a further 370 cycles or so, nearly all in the first ten. A floor: real
    code has more branches to relearn.
  - **How soon it returns:** with every thread given the barrier, no core settled at 64 ns or
    above over two minutes of idle watched every five seconds, or read so after three minutes
    unwatched (four boots; single such readings occurred and were gone at the next). Readings of
    61.5 to 64 came and went on many cores, and on one boot one core read there in about half
    the scans for the whole watch.
  - Under file work a core did turn slow and stay so. In passes of four jobs in a fixed order on
    one CPU (a large write, a `/dev/random` read, a loop writing 50 small files with `fsync` on
    each, timer wakeups), the new slow core was that CPU's and appeared in the scan after the
    loop: in four of eight passes after the barrier, and two of eight after clearing by `HLT`
    instead; never for both CPUs of a boot. The loop is not isolated as the cause: the two jobs
    before it ran first on the same CPU each time, an earlier run of the loop alone after `HLT`
    clears turned nothing slow, and it also starts 50 programs. The `HLT` passes always came
    second, so the difference between four and two says nothing about the two ways of clearing.
  - **What in that loop does it** (five more boots, `w13`: the barrier on every thread, one job
    bound to one of three CPUs, both its threads read at once and two seconds later; "slow" is
    64 ns or above at all four readings, "part-way" any other trial with a reading of 61.5 or
    above; jobs in rotating order, 20 to 30 trials each, jobs compared within a boot; five boots):

    | Boot | Job (starts per trial) | slow | part-way |
    |---|---|---|---|
    | 1 | `sh -c true` | 0 of 21 | 0 |
    | 1 | the whole loop | 2 of 21 | 2 |
    | 1 | 50 files written, `fsync`ed and removed by one process | 0 of 21 | 1 |
    | 1 | 50 starts of `/usr/bin/true` | 2 of 20 | 6 |
    | 2 | 500 forks, no exec | 0 of 20 | 1 |
    | 2 | 500 starts of a static program of three instructions | 0 of 21 | 0 |
    | 2 | 500 starts of a static `libc` program | 0 of 20 | 1 |
    | 2 | 500 starts of `/usr/bin/true` | 9 of 21 | 6 |
    | 3 | 500 starts of `/usr/bin/true` | 8 of 21 | 9 |
    | 3 | 500 starts of a program that needs no library (only the runtime loader runs) | 4 of 21 | 5 |
    | 3 | one process mapping and touching `libc`; anonymous faults; a sample of the loader's and `libc`'s system calls | 0 of 21 each | 0, 0, 3 |
    | 4 | 1,500 starts of the loader-only program | 5 of 21 | 10 |
    | 4 | 1,500 starts through a stand-in loader of one page that only exits | 0 of 21 | 1 |
    | 4 | 1,500 starts of static programs each making one of `sigfastblock`, `sysarch`, `mmap` and `mprotect`, or `getdirentries` | 0 of about 21 each | 0, 0, 0, 2 |
    | 5 | 1,500 starts of the loader-only program | 8 of 28 | 12 |
    | 5 | 1,500 starts through the one-page stand-in, checked to have run | 0 of 28 | 4 |
    | 5 | 1,500 starts of a static program making the loader-only start's whole list of system calls, in order | 0 of 29 | 4 |
    | 5 | 1,500 starts through a stand-in with 32 pages of text run through and 20 pages of data and bss written | 0 of 28 | 5 |
    | 5 | 500 files written, `fsync`ed and removed by one process | 0 of 30 | 2 |

    Every slow trial read fast through the copied entry, so it is the same state. File writes
    are not what does it, even at ten times the loop's: the loop's 51 starts of dynamic programs
    are enough, and starts in which only the runtime loader runs are enough for some of it (a
    full `/usr/bin/true` did more in the same boot). So this is a setter; whether it is what
    leaves cores slow after boot is not tested (in an earlier run, cores other than the job's
    also turned slow).
    Counting also the part-way trials that read raised both at once and two seconds later,
    loader-only starts raised the core in 6 of 21 trials at 500 starts, 14 of 21 and 20 of 28
    at 1,500 (different boots), and `/usr/bin/true` in 4 of 20 at 50, 14 and 16 of 21 at 500;
    no other job did more than twice in a boot, bar the whole loop (3 of 21).
    What the loader does that matters is not found: neither its system calls replayed by a
    static program (traced on the build server, errors ignored), nor an interpreter of a similar
    shape making no calls, nor the kernel's start of a program with a one-page interpreter did
    it.
  - **Stock FreeBSD does the same** (two boots, pinned at 3000 MHz, `w14`: the same trials with
    the barrier written through `cpuctl`; slow is 69 ns or above, fast below 66; `ld-elf.so.1`,
    `/usr/bin/true` and `libc` are byte-identical on the two systems). Controls: each of five
    cores slow at boot stayed slow over two seconds idle and read fast after the barrier.

    | Job | Stock, boot 1 | Stock, boot 2 |
    |---|---|---|
    | 500 starts of `/usr/bin/true` | 3 of 21 | 3 of 21 |
    | 500 starts of the loader-only program | 5 of 21 | 5 of 21 |
    | 1,500 starts of the loader-only program | 8 of 30 | 4 of 30 |
    | `sh -c true` (one start of a dynamic program) | 0 of 21 | 1 of 21 |
    | forks; static program; one-page stand-in; replayed calls; shaped stand-in; files × 10 | 0 in all | 0 in all |

    The barrier returned 28 of the 29 slow cores to fast (the other read 66.0 on one thread).
    So this setter exists under both kernels. Those trials, and the AbyssBSD ones above, also
    suggested that AbyssBSD turned slow nearly three times as often on full starts and that a
    full start did more there than the loader alone. A larger run of both, below, does not bear
    out either.
  - **Full start against loader, both systems** (one boot each, five jobs' worth in two runs of
    four, 36 trials a job; counted alike: both threads at both times, slow 4.5 ns or more above
    the system's fast level, part-way 1.5 ns or more):

    | Job, 500 starts unless said | AbyssBSD slow, part-way | Stock slow, part-way |
    |---|---|---|
    | `/usr/bin/true` (two runs) | 22 and 15 of 71 | 23 and 0 of 72 |
    | loader only (two runs) | 14 and 10 of 71 | 17 and 0 of 72 |
    | loader only, 2,500 starts (the full start's run time) | 10 and 6 of 36 | 9 and 0 of 36 |
    | one small library, no `libc` | 12 and 4 of 36 | 9 and 0 of 36 |
    | `libc` loaded and left unused, no C startup | 10 and 8 of 35 | 11 and 0 of 36 |
    | static program | 0 and 0 of 36 | 0 and 0 of 36 |
    | all the dynamic jobs | **68** and 43 of 249 | **69** and 0 of 252 |

    Fully slow is level between the systems (68 and 69), but counting part-way too AbyssBSD
    left a core off its fast level in 111 of 249 trials against stock's 69 of 252. Counts move
    between boots (`/usr/bin/true`, 500 starts, fully slow over all boots: AbyssBSD 39 of 113,
    stock 29 of 114), so no difference in full flips is shown beyond that. A full start did
    somewhat more than the loader alone, in all four runs on the two systems (45 against 31 of
    143 fully slow, 500 starts each); no rung accounts for it. Five times the loader-only
    starts added almost nothing (9 to 10, and 7 to 9, of 36), so the rate levels off within a
    trial and run time is not shown to be the variable. Per start (`wait4`, 500 starts), which
    AbyssBSD reported as zeros until then (fault and signal counts were never filled in, nor
    was the switch a thread makes in exiting, which FreeBSD's `thread_exit` counts; fixed,
    `misccalls`):

    | Program | AbyssBSD minor, major faults; voluntary switches | Stock |
    |---|---|---|
    | `/usr/bin/true` | 146.5, 0.00; 1.0 | 95.8, 0.00; 2.0 |
    | loader only | 18.5, 0.00; 1.0 | 18.8, 0.00; 2.0 |
    | static program | 47.1, 0.09; 1.1 | 45.4, 0.02; 1.0 |

    So loading `libc` took AbyssBSD about 50 more faults a start than stock. The cause was
    `mmap`: FreeBSD maps what a file or shared memory object already holds as it maps it
    (`vm_mmap_object`, `vm_map_pmap_enter`: the pages in the mapping's first 96, or all of them
    with `MAP_PREFAULT_READ`, which `rtld` passes for a library's segments), and AbyssBSD
    accepted the flag and mapped nothing. It now does as FreeBSD does, for `shmat` too
    (`mapflags`, which also passes on stock FreeBSD 15.1). X870E, 3,000 MHz, the same counter,
    old and new kernels booted in turn:

    | Per start | Before | After | Stock (earlier boot) |
    |---|---|---|---|
    | `/usr/bin/true`, minor faults | 146.5 | 95.5 | 95.8 |
    | loader only | 18.5 | 18.5 | 18.8 |
    | static program | 47.1 | 47.1 | 45.4 |
    | cold `/usr/bin/factor` | 405 | 273, 274 | 273, 274 |

    Time per start (`fork`, `execv`, `wait4` from a dynamically linked parent, pinned to one
    CPU; medians of 15 runs of 500; five such medians for each kernel, from three boots of each):
    `/usr/bin/true` took 280 to 283 µs before and 263 to 268 after, about 6% less. Loader only
    (72 to 75 µs) and the static program (89 to 92) did not change. Stock, one boot: 312, 72 and
    90.

    Dynamic starts report one voluntary switch where stock reports two: not a defect. Stock
    15.1's second is `maybe_yield` in a new thread's first `uiomove` to user space (its
    last-yield tick is still zero), seen with `dtrace` in the build server: one `mi_switch` per
    start of `true`, 500 of 500, from `kern_yield` under `uiomove_faultflag`, the other counted
    switch being the exit. AbyssBSD adds no yield to match the count.

    Closed by time (design step 6): a
    program forked from a dynamically linked parent takes about 29 faults more than one forked
    from a static parent, where on stock the difference is about 5 (`/usr/bin/true`: 123.5
    against 95.5; stock 101 against 96). The slow-core trials above and below were all run
    before the `mmap` change and have not been repeated. Where each system places the images is
    below.

    **Copying the parent's mappings at `fork` was tried and taken out** (`9eec2e5f`, then
    `3f6d5bdc`). FreeBSD copies them (`pmap_copy`); AbyssBSD's child starts with empty page
    tables. The copy gave each page the parent had mapped to the child, read-only, looked up
    from the child's own entries (the parent's entries cannot be copied as they are: the page
    daemon takes a page from its object before it unmaps it space by space). It removed the
    faults and cost more than they did. X870E, 3,000 MHz, two boots each in turn, stock one:

    | | Without | With the copy | Stock |
    |---|---|---|---|
    | `/usr/bin/true` from a dynamic parent, minor faults | 123.4 | 94.4, 95.4 | 101.7 |
    | the same, µs a start | 264 to 268 | 275 to 278 | 305, 307 |
    | static program from a dynamic parent, µs a start | 90 to 92 | 101 to 102 | 91, 92 |
    | loader only from a dynamic parent, µs a start | 73 to 76 | 83 to 86 | 71, 73 |
    | `fork` of a small process, child exits, µs | 31 | 42, 45 | 30 |
    | with 4 MiB of heap written | 33 | 82, 85 | 30 |
    | with 64 MiB | 63 | 695, 700 | 32 |
    | with 512 MiB | 283 | 5,500 | 41 |
    | 64 MiB, and the child reads it all | 2,200 | 800, 810 | 156 |

    A page cost about 40 ns to copy (from the heap sizes). FreeBSD's cost hardly grows with the
    heap; superpages, whose directory entries it copies whole, are the likely reason, not
    measured. `pmap_copy` "is only advisory and need not do anything", so leaving it out stays
    within FreeBSD's behaviour. A copy worth having would need to cost a few nanoseconds a page,
    and superpages for large heaps. The same table shows a gap that is not the copy's: without
    it, `fork` with 512 MiB written takes 283 µs against stock's 41, and a child reading 64 MiB
    2.2 ms against 0.16. (The first was the write protection, fixed in `396175cc`: below,
    "Superpages", it takes 28 µs.)

    **The child's reads are superpages** (2026-12-05, the same machine, stock booted once with
    `vm.pmap.pg_ps_enabled=0`; AbyssBSD has no user superpages):

    | µs a fork | Stock | Stock, no superpages | AbyssBSD |
    |---|---|---|---|
    | small process, child exits | 30 | 29 | 31 |
    | 4 MiB of heap written | 30 | 55 | 33 |
    | 64 MiB | 32 | 449 | 63 |
    | 512 MiB | 41 | 3,378 | 283 |
    | child reads 4 MiB | 37.5 | 93 | 163 |
    | child reads 64 MiB | 156 | 1,641 | 2,200 |

    At `396175cc`, which write-protects only what was written since the last `fork`, AbyssBSD
    takes 27 to 28 µs from no heap to 512 MiB with the child exiting, reservations off or on.
    The child's reads are as before: 4 MiB 155 to 159 µs, 64 MiB 2.2 to 2.4 ms. Stock's
    0.16 ms comes of `fork` copying the parent's 2 MiB entries into the child: promotion alone
    (step 3) leaves the child its read faults, and step 4 is needed too.

    Without them AbyssBSD forks faster than stock at every size, and stock's own copy of 4 KiB
    mappings costs about 25 ns a page. The heap benchmarks are diagnostics: whether superpages
    are needed for the exit depends on the components, and the runs below decide it. The extra
    faults from a dynamic parent (above) go with them.

    Found by kyua on the way (`posixshm_test:object_resize`) and kept: a shared memory object
    shrunk while mapped keeps the pages cut off, zeroed, and only a fault looked at its end, so
    `mmap`'s prefault and the pages mapped beside a fault could reach them; and a private
    mapping's read past the end did not get `SIGBUS` (`mapflags`, which passes on stock 15.1).
  - A mapping made before the shrink went on reading zeros past the end, where FreeBSD removes
    the pages from every mapping (`vm_object_page_remove`) and a touch gets `SIGBUS`. Fixed
    (`0fcc68e6`): an object cut short while held has its cut pages unmapped everywhere before
    they are freed, a frame a transfer may still reach waiting; nothing is put back past the new
    end; tmpfs files end where they end. Review found, besides, that `ftruncate` of an unmapped
    shared memory object could free frames a `pread` was copying from. `mapflags` passes on
    stock 15.1 (ZFS and tmpfs) and on both architectures; kyua's `mmap_truncate_signal` now
    passes. An address space that the unmapping comes to hold last is dropped later
    (`83676f84`).
  - AbyssBSD only: 43 of 249 trials had the lowest of the four readings 1.5 to 4.5 ns above
    fast, and none of stock's 252. In 42 of the 43 all four stayed under the slow threshold,
    mostly between 62 and 64 ns; the two threads differed by over 1 ns at some time in 12. The
    barrier cleared it (the next trial on the core read fast after it, all 43). What it is,
    below.
  - **Turning address randomization off removes it** (one boot each, `w17`/`w18`: address
    randomization on, or off for the job's processes with `procctl(PROC_ASLR_CTL)`, rotating
    within the boot; checked: with it on 50 starts put the program, `libc`, the stack and the
    loader at 50 places, off at one; 36 trials a job):

    | Job, 500 starts | AbyssBSD slow, part-way | Stock slow, part-way |
    |---|---|---|
    | `/usr/bin/true` | 10 and 7 of 35 | 6 and 0 of 36 |
    | `/usr/bin/true`, randomization off | 0 and 0 of 35 | 0 and 0 of 36 |
    | loader only | 8 and 8 of 35 | 6 and 0 of 36 |
    | loader only, randomization off | 0 and 0 of 36 | 0 and 0 of 36 |
    | static program | 0 and 0 of 32 | 0 and 0 of 36 |

    With it off, no trial of 143 set the state; with it on, the usual rate held. Switching it off
    fixed the program, `libc`, the loader and the stack together, at one placement, so which matters
    is not known; the static program was run only with it on. What about randomized starts sets the
    state is open: five times the starts barely raised the rate, which a fixed chance per start of a
    bad address would not explain. User-mode branches at some addresses training a predictor entry
    the `syscall` entry shares would fit the first; it is not shown, nor that every fixed placement
    would be as harmless.
  - **The part-way level** is the same kind of state at less cost: on AbyssBSD, 14 of the 15
    part-way trials had their cycles counted, and 13 of those read fast through the copied entry, as
    all 18 slow ones did. Per `syscall`, the slow ones cost 15 to 23 cycles more through the usual
    entry than the copy with two instruction page walks; 13 part-way ones 4 to 11 more with no walk
    (one 16, with the walks); mispredicts equal.
  - The gate has not been run on the fix. Randomization is FreeBSD's default and turning it off
    is no fix. What remains: an owner's ruling on a state that randomized program starts set on
    both systems.
  - Apart from the per-core state, every CPU at once read 64 to 85 ns twice in the four boots,
    for a scan or a few (once straight after the large write, once 46 s after a boot), and about
    62 on a few other scans. Cause unknown; a benchmark run can fall in one.
  - `getpid` on the gate's CPU read 60.2 to 61.9 ns on the test kernel, run straight after a
    barrier on every thread (three runs in each of four boots; one boot rose 60.3, 61.0, 61.9),
    against stock's 63.9 to 64.7. This is not the gate.
  - FreeBSD's kernel sources (16-CURRENT, which were searched whole; 15.1 was not) define the
    barrier's register and nowhere write it. AbyssBSD could issue it now and then (on a long
    idle, or on a slow timer): at once a second the cost is at least one millionth of a core (a sibling's relearning is
    not measured). It
    bounds how long a core stays slow, not whether work sets it again within the second. Such a
    policy has no FreeBSD precedent and needs a ruling, as would relying on `HLT` or changing the
    gate.
  - The gate itself has not been run on the fix: only `ubench`'s `getpid` line.
  - Stock: with `machdep.idle=hlt`, none of 19 system calls made a core slow, and its copy
    routines lie some 150 KiB from `fast_syscall_common`. As booted, stock still had slow cores
    (four of the twelve measured in one boot, CPUs 10 and 12 in another), which `hlt` cleared in
    the first: its setter is not known either.
- **New baselines after the superpage work** (2026-12-06, `3cf344a4`, reservations and promotion
  on by default; component geometric means against stock FreeBSD 15.1, bound 1.02; every
  component passes). bhyve: `p2` callout .83, ctxsw .34, ipi .82, malloc .66, mtx .90, page .26,
  rw .69, sx .68, tlb .97, wakeup .97; `p3` aml .19, blk .69, dev .09, dma .94, gate .22, intr .44;
  `p4` io .98, pipe .36, proc .72, sig .69, syscall 1.006, vm .52; `p5` fs.tmpfs .88, fs.ufs .74;
  `p6` boot .19, event .62, exec .85, pty .35, thr .55, unix .30; `p7` sendfile .91, tcp .84,
  udp .93; `p11` build .987, kbuild .968, fs.suj .761, swap .824. X870E at 3,000 MHz, three runs a
  side: `p2` callout .83, ctxsw .68, ipi .72, malloc .71, mtx .77, page .35, rw .52, sx .55,
  tlb .94, wakeup .88; `p4` to `p7` event .74, exec .91, fs.tmpfs .94, fs.ufs .78, io .89,
  pipe .82, proc .93, pty .58, sendfile 1.002, sig .88, syscall .90, tcp .83, thr .54, udp .99,
  unix .52, vm .92. AbyssBSD's ESP and root were clean from stock afterwards. Not run: X870E
  `p3`, `p11` and boot; the Orange Pi (with the VectraOS team).
- **User superpages: design** (2026-12-05; steps 1 and 2 of 6 done). The heap numbers above and the extra
  faults of a dynamic parent are the open differences. No gated component has been shown to need
  them (bhyve `build` 1.003, `kbuild` 0.964, below). FreeBSD's design has two halves:
  `vm_reserv.c` reserves a 2 MiB aligned physical block for an object's aligned 2 MiB of indices
  and hands its pages out by offset (a population map; partly filled reservations queued, the
  oldest broken when memory is short); the pmap promotes a full page table whose 512 entries are
  consecutive and alike to one directory entry (`pmap_promote_pde`, keeping the table aside),
  and demotes it before anything touches part of it (`pmap_demote_pde`); `vm_fault` maps a full
  reservation large at once, and `pmap_copy`, `pmap_protect_pde` and `pmap_remove_pde` handle
  the large entry whole. In steps, each complete and tested on both architectures before the
  next:
  1. **Done** (2026-12-05; no user space holds a large leaf yet). `lib/cpu/pt`: every range
     operation understands a 2 MiB user leaf. `clear`, `protect` and `age` passed large leaves
     by, which would be a defect once a user space holds one. A range covering the leaf acts on
     it; `clear` or `protect` of part of it demotes
     first, into a table set aside at promotion or else a new one; with no memory for one, the
     whole mapping goes and faults back in (`pmap_demote_pde_abort`; only a wired mapping must
     keep its table). Aging never demotes: as `pmap_ts_referenced`, the referenced bit the 512
     pages share is cleared when the one page a hash of address and space picks is asked about.
     Callers that count 4 KiB mappings (the test kernels' accounting) count all of a large
     leaf's. arm64 breaks before it makes, as FreeBSD's pmap does. Host tests.
     Measured at `b0240e03` with `p4`, which should not move since nothing uses large leaves:
     bhyve, AbyssBSD's `vm` and `proc` times within 1% of `37d6ba5d`'s. X870E, `vm` within 1.4%;
     `proc.fork` has two levels there, about 16,350 and 17,450 ns, which both the kernel before
     and this one land on from boot to boot (three boots each, in turn: before 16.3, 17.4, 16.3;
     after 17.5, 17.5, 16.4), and `proc.vfork_exec` moves with it. The upper level is 1.11 of
     stock's `fork`, and the component, 1.00 to 1.02, is the closest to the bound there.
  2. **Done** (2026-12-05; off unless asked for). Reservations in `sys/vm`
     (`object/reserv.rs`), for a process's anonymous objects and shadows. Anonymous memory needs
     no aligned placement (`vm_map_find` drops `VMFS_OPTIMAL_SPACE` with no object yet): an
     object is coloured by the address of its first fault (`vm_object_color`), so that a block of
     indices lines up with 2 MiB of addresses wherever the mapping lies. Mappings of 2 MiB or
     more of existing objects are what get aligned addresses (`pmap_align_superpage`; step 6). A
     fault whose 2 MiB, by colour, lies within the entry claims its frame from the block, zeroed
     or copied then, not before. As FreeBSD's `vm_reserv_array`, a reservation is found by its
     physical block (a table per segment), so freeing a page finds it whichever object holds the
     page: the frame goes back to the reservation, and a block none of whose frames is claimed is
     freed whole. The reservation is broken, its unused frames going to the buddy allocator in
     runs, when its object goes with frames still claimed elsewhere (a collapse moves pages and
     breaks it, where FreeBSD's `vm_reserv_rename` moves it), or when the page daemon wakes or a
     page cannot be had, those longest unchanged first; full ones are not on that list. No
     reservation is made where taking the block would wake the daemon, over a range that already
     holds a page, or for `tmpfs` files. Step 3 must require all 512 pages to sit at their own
     frames (`pfn == base + k`) before it promotes. The switch is FreeBSD's tunable,
     `vm.pmap.pg_ps_enabled` (arm64 `vm.pmap.superpages_enabled`), 0 to turn them off; on by
     default, as FreeBSD's tunable is, since the `fork` fix below (until then off). Counts: `vm.reserv.{made,failed,filled,freed,broken,reclaimed}`. Host tests
     and the memory and low-memory kernel tests pass on both architectures, switch off and on.
     Cost with the switch on and nothing yet to gain, AbyssBSD's own times, switch off to on.
     At `68d7e798`, bhyve `p4`: `proc.exec` +7%, `vfork_exec` +7%. A profile put 4% of busy time
     in taking each block as 512 single pages and checking them back in; since `1b50610b` a
     block stays one allocation until its reservation breaks, and bhyve's costs are `exec`
     +3.9%, `vfork_exec` +3.8%, `fault.anon` +2.6%, `fork`, `cow`, `mmap` no worse. X870E at
     `1b50610b`, one kernel booted off and on in turn, three boots each, 3000 MHz, medians:
     `exec` +4.3%, `vfork_exec` +3.7%, `fork` +0.7% (its two levels), `fault.anon` -6.5%,
     `fault.cow` -11%, `mmap` +0.6%, `getpid` +0.8%. About four reservations are made for each
     program started. A bhyve profile at `1b50610b` puts about 2.3% of `exec`'s busy time, with
     the switch on, in claiming a frame and in what leads there (`claim`, `claim_in`,
     `insert_reserved`, `reservations`, `reserve_block`), and some 0.5% more in freeing; no
     part of steps 3 to 6 takes that back. The large heap has what promotion needs: `forkheap`
     filled some 324 reservations and none failed. Not measured: `swap`, the footprint.

     With that cost, the X870E's `proc`, 1.001 of stock with `fork` at 1.077, would not have
     stayed within the gate, and the cause of the `fork` gap was found: AbyssBSD
     write-protected every writable entry at each `fork`, where `vm_map_copy_entry` protects
     only those not already marked `MAP_ENTRY_NEEDS_COPY`. Fixed (`396175cc`): bhyve
     `proc.fork` 20,947 to 16,560 ns (profiled runs). The X870E gate with reservations on, three
     runs a side against stock: `proc` 0.913 (`fork` 0.787, `exec` 0.977, `vfork`+`exec`
     0.988), `vm` 0.916 (`fault.anon` 0.898, `fault.cow` 0.840, `mmap` 1.020), `syscall` 0.980,
     and `io`, `pipe`, `sig` pass. The Orange Pi is with another team: arm64 is on by default
     with only QEMU's tests, its performance not measured. Bhyve against stock with reservations on (`40675623`): `p4`, three runs a side,
     `proc` 0.734, `vm` 0.483, `syscall` 1.010; `p11`, one run, `build` 1.004 (clean 1.001,
     incremental 1.008; 1.003 at `37d6ba5d`), `kbuild` 0.970, `swap` 0.857, `fs.suj` 0.744. All
     pass.
  3. **Done** (2026-12-05; not yet measured). Promotion: after a fault, or after pages are
     mapped ahead, into a reservation all of whose frames are claimed, the page table's 512
     entries are checked, and if they map consecutive frames from an aligned one, all alike, one
     2 MiB entry replaces the table (`pmap_promote_pde`); so a copy-on-write page, read-only
     among writable ones, keeps its table. The whole 2 MiB is flushed and the old table set
     aside for the demotion, which every range operation and every single page's replacement
     already did (step 1): a partial `munmap` or `mprotect`, copy-on-write, the page daemon's
     revocation and debugger writes need nothing of their own. The set-aside tables are not tied
     to their addresses, as FreeBSD's are: their contents are rewritten at demotion. Wiring needs
     no demotion, `mlock` being accounting only. A fault that finds a large mapping already
     giving what it wants leaves it. arm64 breaks before it makes, and a kernel access that may
     not fault looks again under the tables' lock. The page tables keep no dirty bit, so none is
     lost. Counts: `vm.pmap.pde.{promotions,p_failures,demotions}`. Host tests, a kernel test on
     both architectures, the boot tier, stress, and a reading review
     ([UNSAFE-REVIEW.md](UNSAFE-REVIEW.md)). Not done here: a fault mapping a full reservation
     large at once (`vm_fault_soft_fast`).
  4. **Done** (2026-12-05; not yet measured). `fork`: the write protection acts on large entries
     (step 3), and the child gets a copy of each 2 MiB leaf the parent then has inside one
     copy-on-write entry (`pmap_copy`'s large case), made with the parent's map locked, so that
     the page daemon, which takes the parent's mapping before it frees a page, cannot free one
     between. The child's first write to a page, or the daemon's revocation, takes its copy
     apart as for the parent. Host test and the promotion kernel test on both architectures.
  5. What programs see: `AT_PAGESIZESLEN`, `getpagesizes`, `mincore`'s super bit, and the
     switches' sysctls.
  5. **Done** (2026-12-06). `AT_PAGESIZES` and `hw.pagesizes` list 2 MiB after the base page on
     amd64 when superpages are on (`vm.pmap.pg_ps_enabled`); `mincore` already gave the size's
     index. arm64 stays at the base page: FreeBSD lists its 64 KiB contiguous size between, which
     these tables do not use. The kyua case `mlock__superpage_fault` passes (2026-12-06): shared
     memory objects (`shm_open`) take reservations as a process's anonymous memory does
     (`Object::reserving`), and `mlock` maps what is resident of its range, so that a locked
     mapping is large where a block is full (`vm_map_wire` faults each page in). Files' own
     objects and `tmpfs` files are still without reservations: their sizes move and their
     pages fill by writes.
  6. **Not done, and not needed** (2026-12-06). File objects, and then the 4 KiB part of
     `pmap_copy`: the 29 faults are of small mappings (libraries), which superpages of the heap
     do not remove, so the copy would have to cost a few nanoseconds a page and be judged by
     time. By time there is nothing to win: a start of `/usr/bin/true` from a dynamic parent
     takes 264 to 268 µs on AbyssBSD against stock's 305 and 307 (table above, taken with the
     extra faults), and the copy made it slower. A fork that execs at once copies pages the
     child throws away. FreeBSD calls `pmap_copy` advisory. The faults stay as a count, not a
     gap. Steps 4 and 5's measured results are below.
  Each step is held to the gate (`vm`, `proc`, `build`) as well as to the heap table. It is a
  restructure of the pmap and the physical allocator's users, of weeks, not days.
- Found on the X870E on the way, under the 30 November kernel: two files in `/var/spool/dma` held
  a link count of 2 for one name, on a root marked clean (repaired with `fsck_ffs -y`). It fits
  the lost soft-updates dependencies fixed in P11.1, which that kernel lacked; not proven. After
  a day's reboots of `320936c7` the root checked clean at 06:20, but the ESP had "next free
  cluster in FSInfo block not free", which it had not before: not yet chased. `/var/db/entropy`
  was owned by `root`, so `save-entropy` failed every 11 minutes (owner set to `operator`).
- **Baselines at `37d6ba5d`** (2026-12-05; both machines ran that kernel), after the shrink fix.
  AbyssBSD's time over stock 15.1's, geometric mean by component; the bound is 1.02. Bhyve: three
  runs a side, `p11` one. X870E: three runs a side, both at 3,000 MHz
  ([p2](../tests/perf/x870e/results/2026-12-05-37d6ba5-p2-pinned3000.txt),
  [p4-p6](../tests/perf/x870e/results/2026-12-05-37d6ba5-p4-p6-pinned3000.txt),
  [p7](../tests/perf/x870e/results/2026-12-05-37d6ba5-p7-pinned3000.txt)). The bhyve reports are
  on the build server under `~/abyss/ci/perf/20261205-{105601,110920,111229,111659,112402,113658,115612}-exit/`.
  **Every component run passes.**

  | Suite | Component | Bhyve | X870E |
  |---|---|---|---|
  | `p2` | `callout` | 0.821 | 0.852 |
  | `p2` | `ctxsw` | 0.352 | 0.674 |
  | `p2` | `ipi` | 0.825 | 0.708 |
  | `p2` | `malloc` | 0.665 | 0.702 |
  | `p2` | `mtx` | 0.906 | 0.712 |
  | `p2` | `page` | 0.254 | 0.373 |
  | `p2` | `rw` | 0.656 | 0.519 |
  | `p2` | `sx` | 0.662 | 0.543 |
  | `p2` | `tlb` | 0.954 | 0.948 |
  | `p2` | `wakeup` | 0.976 | 0.856 |
  | `p3` | `aml` | 0.192 | not run |
  | `p3` | `blk` | 0.720 | not run |
  | `p3` | `dev` | 0.044 | not run |
  | `p3` | `dma` | 0.935 | not run |
  | `p3` | `gate` | 0.232 | not run |
  | `p3` | `intr` | 0.445 | not run |
  | `p4` | `io` | 0.969 | 0.953 |
  | `p4` | `pipe` | 0.351 | 0.810 |
  | `p4` | `proc` | 0.733 | 1.001 |
  | `p4` | `sig` | 0.694 | 0.873 |
  | `p4` | `syscall` | 1.012 | 0.957 |
  | `p4` | `vm` | 0.463 | 0.959 |
  | `p5` | `fs.tmpfs` | 0.832 | 0.963 |
  | `p5` | `fs.ufs` | 0.740 | 0.797 |
  | `p6` | `boot` | 0.160 | 0.854 |
  | `p6` | `event` | 0.617 | 0.742 |
  | `p6` | `exec` | 0.791 | 0.886 |
  | `p6` | `pty` | 0.340 | 0.544 |
  | `p6` | `thr` | 0.539 | 0.555 |
  | `p6` | `unix` | 0.289 | 0.517 |
  | `p7` | `sendfile` | 0.940 | 1.002 |
  | `p7` | `tcp` | 0.827 | 0.876 |
  | `p7` | `udp` | 0.929 | 0.997 |
  | `p11` | `build` | 1.003 | not run |
  | `p11` | `fs.suj` | 0.780 | not run |
  | `p11` | `kbuild` | 0.964 | not run |
  | `p11` | `swap` | 0.867 | not run |

  - X870E `p3` (2026-12-06, `5d4d58b3`, three runs a side at 3000 MHz, the media NVMe `nda1`
    named by `abyss.bench.nvme` and `debug.kbench.nvme`): `aml` 0.125, `blk` 1.000, `gate` 0.221,
    `intr` 0.221 pass; **`dma` was 1.075**: 11.7 ns on stock, 12.6 ns here, interval [1.075, 1.081]. The machine has no virtio-blk disk, so `vtbd` and `dev.vtblk` are not measured there. Counted with the core's performance counters on both systems (instructions retired per `dma.map`): stock's load, two syncs and unload took 181; AbyssBSD's map took 214 and its unmap 11. Of the 214, about 75 were the splitting of the buffer's range into segments, called out of line for the usual buffer of one range that is one segment. That case now skips it (`7076b3c5`): map takes 137. Rerun, three runs a side: `dma.map` 8.3 ns, `dma` 0.714; every `p3` component passes (`aml` 0.127, `blk` 1.000, `dma` 0.714, `gate` 0.221, `intr` 0.202). The x86_64 boot case passes.
  - X870E `p11` (2026-12-07, `1f15a17b`, three runs a side at 3000 MHz; `tests/perf/x870e/perf-x870e.sh WORKDIR 3 p11`
    runs it, `p11-prepare.sh` puts the toolchain and sources on AbyssBSD's root once, and stock FreeBSD builds in a
    chroot of that root; the swap part boots both sides with `hw.physmem=2G` and stock's own swap partition):
    `build` 0.999, `fs.suj` 0.793, `kbuild` 1.007, `swap` 0.785; all pass. The first runs failed `build`
    (1.049; `build.clean` 450 s against stock's 410 s, every run). Per-crate compile times were equal on both
    systems, but AbyssBSD's cargo ran about 4 compiles at once where stock's ran 12 to 20. Cargo's jobserver
    helper thread had been asleep in `read` on the token pipe since the start of the build, and the tokens
    written back never woke it. A pipe write cleared the one "a reader sleeps" flag and woke every sleeper; a
    sleeper whose byte another reader (a rustc, reading tokens from the same pipe) took went back to sleep
    inside the wait with the flag still clear, so the next write woke nobody. The flag is now set again in every
    sleep condition, as FreeBSD sets `PIPE_WANTR` before every `msleep` (`1f15a17b`); `tests/user/pipes.c`
    `sleepers` failed 292 of 300 rounds before. A fault out of order on a mapped file now reads the 16-page
    cluster about it, as `vm_fault` does (`b7d57693`): a clean self-build's major faults fell from 174k to 17.6k
    and its context switches from 910k to 34k. That change alone did not close the gap, and neither did
    anything else but the pipe. `kbuild.toolchain` and `kbuild.kernel` are noisy on both sides (stock's
    toolchain took 64.8, 65.1 and 67.6 s). Still over as single benchmarks: `fs.suj.par_create` 3.04 (1.56 µs
    on stock, 4.74 here), `fs.suj.create` 1.19, `swap.in` 1.31; their components pass.
  - X870E `boot` (2026-12-07, `92c47a22`, five fresh boots a side; `perf-x870e.sh WORKDIR 5 boot`): `boot.kernel`
    0.854 (7.80 s against stock's 9.13). It is read from inside the machine, which favours stock, and `boot.rc` is not
    comparable there ([tests/perf/README.md](../tests/perf/README.md#suite-p6)).
    The Orange Pi is out of scope (the board is with another project).
  - X870E `syscall` is 0.957 (1.040 at P10's exit). Three boots a side of a benchmark with two
    levels is weak evidence, and the question of the owner's ruling above stays open. The
    slow-core trials were not repeated after the `mmap` change.
  - Closest to the bound on the X870E: `sendfile` 1.002, `proc` 1.001 (`proc.fork` 1.077).
  - The largest single benchmarks over, all in bhyve and in components that pass:
    `fs.suj.par_create` 2.67, `swap.in` 2.05, `fs.tmpfs.create` 1.53 (the two levels noted
    above), `fs.tmpfs.fsync` 1.27.
  - After the runs, AbyssBSD's ESP and root on the X870E checked clean from stock.
- The X870E report tool stamps the revision checked out when the report is made. The
  2026-12-05 reports say `37d6ba5d`, the deployed kernel's (edited from `afc771e4`, which
  changes only the scripts).
- A full run of `p11` takes about 50 minutes a system, so three runs are some five hours.

- **The P11 suite** (PERFORMANCE.md §5): the AbyssBSD build, clean and incremental, on both
  systems; `make buildkernel`; SU+J metadata workloads; swap in and out under pressure. Idle power
  and wake latency are recorded where measurable, and do not gate.
- Say how each new benchmark maps to components, and audit each path against FreeBSD's design
  before tuning.
- Close R3's items.
- Run the cumulative suite in bhyve, on the X870E, and on the Orange Pi. The board runs early in
  this milestone, since it is the longest since gated.
- **Exit:** every component within 2% on all three.

### P11.8 arm64 self-hosting, on the board
- **Removed from scope (owner, 2026-12-06):** the board is with another project for testing. So are the board's performance gate and exit runs. arm64 is covered in QEMU.
- P11.1 and P11.2 on the Orange Pi's own AbyssBSD disk. Emulation is too slow for this.
- Start it as soon as P11.2 passes, so that arm64 defects do not wait for the end.
- The board's boot disk is never written; a self-built kernel is installed as `xtask deploy`
  installs one.
- **Exit:** the board builds, boots, and rebuilds AbyssBSD.

### P11.9 Documents
- **Installation guide:** how to put v1.0 on a disk with what exists. INSTALLER.md is the design
  of the graphical installer, which belongs to M-D.5.
- **Supported hardware list:** from HARDWARE.md's driver matrix, with each entry's evidence.
- **compat-deviations:** a pass over every row; drop what is no longer so.
- **Exit:** someone following the guide installs AbyssBSD on a fresh VM disk (scripted).
- **Done (2026-12-08):** [INSTALL.md](INSTALL.md), [SUPPORTED-HARDWARE.md](SUPPORTED-HARDWARE.md), and the
  pass over [compat-deviations.md](compat-deviations.md). `cargo xtask --remote install-test --arch <a>` runs
  the guide's own commands onto an empty disk and boots it; both architectures pass (x86_64 in bhyve, aarch64
  in QEMU). It found one defect: `swapinfo` could not name a swap device (`vm.swap_info` gave number 0).

### P11.10 v1.0 exit runs
On one kernel; a kernel change means they run again.
- CI, whole, on both architectures; the stress tier. No day-long soaks.
- kyua on both architectures.
- The performance gates on all three platforms.
- Self-build and boot on both architectures; `sshd` and `pkg install` on both machines.
- fsx with `fsck_ffs`, and `fsck_msdosfs` of each ESP from the other system.
- `install-test` on both architectures (P11.9's exit, on the settled kernel).
- **Exit:** C1-C7, each with its evidence in ROADMAP. Closing the phase is the owner's call.
- **Run (2026-12-08, `dc057fd`):** everything above that does not need the Orange Pi passed; the
  evidence is in [ROADMAP.md](ROADMAP.md) (Phase 11, "v1.0 exit evidence"). Not run, because the
  board is out of scope: arm64 kyua, self-build, `sshd` and `pkg install`, `fsck_msdosfs` of the
  board's ESP, and the board's gates.
  The owner closed the phase the same day.

## 4. Order

```
P11.0 -> P11.1 -> P11.2 -> P11.8 (arm64, the board)
            |
            +--> P11.3 swap ---------+
            +--> P11.4 SU+J ---------+--> P11.7 performance --> P11.10 exit
            +--> P11.5 hardening ----+          ^
            +--> P11.6 kyua triage -------------+
                                     P11.9 documents ----------^
```

P11.3 to P11.6 can run side by side. P11.3 and P11.4 both touch the VM and UFS write paths, so
their integration is serial. The bulk part of P11.6 and the `unsafe` review need no new kernel
features and suit parallel work.

## 5. Every other "P11" tag

To be retagged as R2 ruled.

| Where | What it defers to P11 | Goes to |
|---|---|---|
| ROADMAP P11, IOMMU.md §9, DRIVER-MODEL.md §8.4 and §16, ADR-0022, HARDWARE.md, BHYVE.md §508, GRAPHICS.md | DMAR, AMD-Vi, interrupt remapping, SMMUv2, IOMMU groups, bhyve passthrough | Post-v1.0 |
| DRIVER-MODEL.md §8.5, §9.3, §14, GRAPHICS.md, DESKTOP.md §11.3, BOOTSPLASH.md | Suspend and resume, runtime PM, `PerfDomain`, hotplug, ACPI buttons and lid, suspend animations | Post-v1.0 (M-D lists its own needs) |
| compat-deviations (`cpuN`), HARDWARE.md (idle and timer rows), `cdns-gpio` | Idle states, broadcast timer, GPIO wake | Post-v1.0 |
| MACPRO.md | `_CST` | Post-v1.0; its own track |
| VFS.md §1.2 | SU+J | P11.4 |
| BOOTSPLASH.md | `fsck` after an unclean shutdown | P11.4 |
| MULTIUSER.md §1.2, ROADMAP P9 | Swap, pageout, dump devices | P11.3 |
| HARDWARE.md §5 | The X870E's other disks read-only until P11 | Kept read-only through v1.0 |
| PERFORMANCE.md §5 | The P11 suite | P11.7 |
| MANUALS.md | D1 by P11's documentation item | Post-v1.0 |
| VISION goal 5 and C3 | `pkg`, `sshd` | Met |

## 6. Rules carried into the phase

- The X870E: AbyssBSD writes only its own NVMe, chosen by serial number. Never Fedora's disk, ESP
  or boot entry, nor the data disks.
- The Orange Pi: never write its boot NVMe.
- At the end of each run on a machine, check AbyssBSD's ESP with `fsck_msdosfs -n` from the other
  system. P10's "fsck clean" never covered it. Under AbyssBSD use `/boot/efi`.
- No timing-dependent tests (`timing:` takes a case out). No day-long soaks.
- Performance: audit the path against FreeBSD's design before tuning; gates are by component.
- FreeBSD is the behavioral reference, never transliterated. No GPL sources. No external crates.

## 7. Risks

| Risk | Why it matters | What is done about it |
|---|---|---|
| The build finds deep VM, thread or file-system bugs | C4 and C6 | P11.1 first, with stock as the oracle for each step |
| Swap changes the VM's hot paths | C7 | Audit first; P11.7 after; the `vm` and `p2` components rerun when it merges |
| SU+J loses data | Trust | Stock `fsck_ffs` as judge, crash injection both directions, never on a disk with data we care about |
| Mitigations cost more than FreeBSD's | C7 | Match stock's choice per machine; measure each |
| `unsafe` review becomes a rubber stamp | C6 | The record names invariants and findings; a check reopens changed modules; reviews not anchored on the author's reasoning |
| The board's occasional failed reboot needs a power cycle | P11.8 and the exit runs | Plan board runs where someone can power-cycle it |
| Parallel work on unmerged branches collides with this phase | Lost time | Check P11.0's list before editing shared code; ask what exists of kernel dumps before P11.3 |
