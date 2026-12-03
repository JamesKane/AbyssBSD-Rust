# Hardening

What protects the kernel from user programs and from its own mistakes, what proves each
protection is on, and what stock FreeBSD 15.1 does on the same machines. Written for P11.5
(PHASE11.md); the `unsafe` review's record is [UNSAFE-REVIEW.md](UNSAFE-REVIEW.md).

## 1. What is on, and the test that fails without it

| Protection | Where it is turned on | The test |
|---|---|---|
| The kernel cannot run user pages (SMEP on amd64; on arm64 every user page is privileged execute-never) | `arch/x86_64/src/user.rs` (`CR4.SMEP`); the page-table attributes in `lib/cpu/pt` | `kernel_cannot_touch_or_run_user_pages` maps a page into a process with a `ret` in it and calls it from the kernel (`arch::fixup::probe_exec`): the call must fault |
| The kernel cannot read or write user pages outside a copy routine (SMAP on amd64, PAN on arm64) | `arch/x86_64/src/user.rs` (`CR4.SMAP`, `stac`/`clac` in the copy routines, `clac` at every trap entry); `arch/aarch64/src/user.rs` (`PSTATE.PAN`) | the same test reads the page with `probe_read`: the read must fault where the processor has the feature (`has_smap`, `has_pan`). With the two `CR4` bits left clear the test fails (checked by hand, 2026-12-02) |
| No kernel mapping is both writable and executable | `kernel/src/mm/mod.rs` builds the image's mappings by section; the direct map is never executable | `no_kernel_mapping_is_writable_and_executable` walks every leaf of the kernel's page table, the direct map included, and also requires that some leaf is executable and some writable (so that the walk saw the image) |
| The kernel's image is at a random address (KASLR): 256 places 2 MiB apart, from the firmware's random number protocol | `boot/loader` | boot cases `x86_64-kaslr` and `aarch64-kaslr` boot three times and fail if the three slides are equal; `kaslr_slide_is_aligned` checks each |
| A bad return to user mode does not fault in the kernel with the user's state (`iretq` to a non-canonical address) | `arch/x86_64/src/trap.rs` (as FreeBSD's `doreti_iret_fault`) | `tests/user/badrip.c`: `setcontext` to a non-canonical program counter kills the process with a signal, or runs its handler |
| A non-maskable interrupt, a double fault and a machine check find the kernel's per-CPU data whatever the interrupted code had loaded | `arch/x86_64/src/trap.rs`, `gdt.rs` (the per-CPU pointer is stored above each of their stacks, as FreeBSD's `nmi_stack`) | `nmis_are_taken_and_returned_from` sends itself eight |

The tests are kernel tests (`cargo xtask test --tier boot --case x86_64` or `aarch64`) unless a
boot case is named.

## 2. Kernel addresses an unprivileged program can see

The slide hides where the image is. FreeBSD 15.1 on amd64 and arm64 does not move its kernel, and
shows kernel addresses freely; the table says where AbyssBSD differs because of the slide.

| Interface | FreeBSD 15.1 | AbyssBSD |
|---|---|---|
| The message buffer (`dmesg`; `security.bsd.unprivileged_read_msgbuf` is 1 on both) | boot messages with kernel addresses | No message has the image's address or the slide. The kernel's first line had both until P11.5; now only a test kernel prints them. The loader prints the slide on the firmware's console, which is not in the message buffer, and a panic's report has addresses |
| `kldstat(2)` (`kldstat`) | the image's address | the link address, without the slide |
| `kern.proc.*` (`ps`, `procstat`): `struct kinfo_proc` | `ki_paddr`, `ki_addr`, `ki_tdaddr`, `ki_pcb`, `ki_kstack`, `ki_fd`, `ki_vmspace`, `ki_wchan` and others | only `ki_wchan`, the address of what a thread sleeps on; one inside the image is reported without the slide. The others are zero |
| `kern.proc.filedesc` (`procstat -f`, `fstat`): `struct kinfo_file` | addresses of sockets, protocol blocks, pipes, queues | the same fields, as the tools compare them: heap addresses |
| `kern.proc.vmmap` | the object's address | `kve_type_spec` of an anonymous mapping: a heap address |
| `net.inet.*.pcblist`, `kern.ipc.pcblist` (`netstat`): `xso_so`, `so_pcb`, `xt_inp` | socket and protocol block addresses | the same: heap addresses |
| `/dev/mem`, `/dev/kmem` | mode 0640, `root:kmem` | the same |

Heap addresses are in the direct map, which is at a fixed address on both systems. Who may see
another user's processes and sockets is FreeBSD's rule on both (`security.bsd.see_other_uids`,
`see_other_gids`, `see_jail_proc`).

## 3. Mitigations for speculative execution

Read from stock FreeBSD 15.1-RELEASE (`sysctl machdep.mitigations vm.pmap.pti`), not assumed:

| Setting | i7-12700KF, bare (the build server) | The same in a bhyve guest (2026-12-02) | AbyssBSD |
|---|---|---|---|
| `machdep.mitigations.flush_rsb_ctxsw` | 1 | 1 | 1: the return stack buffer is filled on every context switch (`arch/x86_64/src/context.rs`, 32 calls as `rsb_flush`), where the processor has SMEP. Tunable `machdep.mitigations.cpu_flush_rsb_ctxsw`, writable sysctl, as FreeBSD |
| `machdep.mitigations.ibrs.active` (`hw.ibrs_active`) | 0 (`ibrs.disable=1`) | 0 | 0, read-only: there is no code to turn it on |
| `machdep.mitigations.ssb.active` | 0 | 0 | not done (no sysctl) |
| `machdep.mitigations.mds.state` | inactive | inactive | not done |
| `machdep.mitigations.taa.state` | TSX not present | TSX not present | not done |
| `machdep.mitigations.rngds.state` | Not applicable | Not applicable | not done |
| `machdep.mitigations.zenbleed.state` | Not applicable | Not applicable | not done (Zen 2 only; the X870E's processor is Zen 4) |
| `vm.pmap.pti` | 0 | 1 | 0, read-only: there is no page-table isolation |

- **The guest's `vm.pmap.pti=1` is bhyve's doing**: it does not pass `IA32_ARCH_CAPABILITIES`
  through, so the guest cannot see that the processor is immune to Meltdown (`RDCL_NO`). The
  performance harness has always set `vm.pmap.pti=0` in the FreeBSD guest for that reason
  (PERFORMANCE.md §4).
- **The X870E (Ryzen 9 7900X)**, read under its FreeBSD 15.1-RELEASE on 2026-12-02
  (`tests/corpus/x870e/freebsd/sysctl-mitigations.txt`): `machdep.mitigations.flush_rsb_ctxsw: 1`,
  `ibrs.active: 0` (`ibrs.disable: 1`), `ssb.active: 0`, `mds.state: inactive`,
  `taa.state: TSX not present`, `rngds.state` and `zenbleed.state: Not applicable`,
  `vm.pmap.pti: 0`. The same one setting as on the Intel machine, and AbyssBSD applies it.
- **The Orange Pi 6 Plus (Cortex-A720 and A520)**, read from the board's FreeBSD (16.0-CURRENT,
  the FreeBSD it has; `tests/corpus/opi6p/freebsd/sysctl-a.txt`, captured 2026-11-09, and
  read again on 2026-12-03 with the same values, `sysctl-mitigations.txt` beside it):
  `hw.feat.feat_csv2_missing: 0` (the branch predictor hardening call is not in use),
  `hw.feat.feat_ssbs_missing: 0` (nor the speculative store bypass workaround),
  `hw.feat.errata_multi_tlbi: 0` (nor the repeated TLB invalidation), and no leaf under
  `machdep.mitigations`. So stock applies no mitigation there, which agrees with the 15.1 source
  (`sys/arm64/arm64/spec_workaround.c`, `cpu_errata.c`: the firmware calls are for Cortex-A57,
  A72, A73, A75 and ThunderX2 and for processors without `SSBS`). AbyssBSD applies none.
  `machdep.mitigations` exists and is empty, as there. The same capture has
  `hw.feat.feat_pauth: 1`: stock's kernel uses pointer authentication on the board (§4).

**Not implemented, and what it means.** Everything in the table but the return stack buffer
flush. On the reference machines stock leaves all of it off, so the posture is the same. On a
processor that needs page-table isolation (Intel before the `RDCL_NO` generations: the Mac Pro
2013's Ivy Bridge-EP is one) stock turns it on and AbyssBSD cannot: on such a machine a user
program can read kernel memory through Meltdown. Likewise the MDS buffer clearing is off by
default on stock but can be turned on; here it cannot. Both are recorded in compat-deviations.

## 4. Stack canaries, pointer authentication, branch target identification

Stable Rust 1.99 has none of the three: `rustc -C help` lists no stack protector and no branch
protection option; both are `-Z` options of the nightly compiler (ADR-0003 rules nightly out).
The kernel and the loader are therefore built without stack canaries, and on arm64 without
pointer authentication of return addresses and without landing pads. FreeBSD's arm64 kernel
uses pointer authentication when the processor has it (`sys/arm64/arm64/ptrauth.c`); its amd64
kernel has stack canaries. User programs are FreeBSD's own binaries and keep what they were
built with: the kernel hands them the pointer authentication keys' features only as far as it
implements them (none: `ID_AA64ISAR1_EL1`'s fields read as zero to user programs). To look at
again when a stable compiler has the options.

## 5. Known defects

Every open crash, hang, corruption or leak known on 2026-12-02, and whether it is a
memory-safety bug.

### Found by the `unsafe` review and fixed

Twenty findings were defects; each is in UNSAFE-REVIEW.md under its module with its resolution.
In short:

| Defect | Fix |
|---|---|
| amd64: a non-maskable interrupt, double fault or machine check taken in the few instructions where the kernel runs with the user's GS base used the user's GS base | the handlers compare the base with the per-CPU pointer stored above their stack (`arch/x86_64/src/trap.rs`, `gdt.rs`) |
| amd64: `iretq` to a non-canonical address faulted in the kernel on the user's GS base | the fault becomes the user's (`doreti_iret_fault`) |
| amd64: a second non-maskable interrupt on one CPU overwrote the first's frame | the handler moves its stack pointer while it runs; a nested one is dropped |
| amd64: the kernel's entry points called Rust with a misaligned stack | aligned |
| amd64: no `clac` at trap entry (a trap inside a copy routine left user access open in the handler) | `clac` where the processor has SMAP |
| A mutex or read-write lock's spinner, and priority propagation, read the owner's `Thread` after it could be freed | an epoch section covers the read; a thread's memory is freed after every section that could see it ends (`sys/sched/src/lock/epoch.rs`, `thread.rs`) |
| A thread created before the floating point state's first image existed copied from a null pointer | creation fails instead |
| A mount's root vnode could be reclaimed while mounted, after an `unlink` of a name for it | a root stays until its unmount |
| A callout whose handler arms it again survived `drain`, and ran after its memory was freed | `drain` stops the handler's arming (`cc_exec_waiting`) |
| `Timer::reset` held two mutable references to one timer's state; `Timer::drain` could miss a handler that had armed itself again | one reference; `drain` looks again |
| arm64: the interrupt translation service's tables were freed on an error path after the hardware had been given them | they are kept |
| A secondary CPU that started late, after the boot CPU gave up on it, ran on a stack that had been freed | it is counted lost and its stack kept; no more CPUs are started after one |
| The panic report took the console's lock by force while its owner was still running | only once the other CPUs are stopped |
| `ptrace` and `/proc` style memory access read device memory through the direct map | refused for a device mapping |
| `ptrace` used a thread's trap frame after the thread could exit | the thread list's lock is held |
| A core dump read the dumping thread's own floating point state and thread pointer from where they were last saved, not the processor | the live state is used |
| arm64: a CPU with a longer SVE vector length than the boot CPU's would write past a thread's save area | every CPU is set to the boot CPU's length; one that cannot be is a panic at start |
| arm64: firmware calls did not say that the firmware may change `x4` to `x17` | declared |

The second review, of what those fixes changed, found three more, and the list's own seeds one:

| Defect | Fix |
|---|---|
| An NMI's report during a panic forced the console's lock while the panicking CPU held it | an NMI's report never forces it |
| `ptrace` and a core dump read or wrote a stopped thread's saved floating point state and thread pointers while a wakeup of the stop queue could be switching the thread in and out | the access runs with the thread held asleep (`Thread::while_asleep`) |
| `nvme`: an attach that failed after enabling the controller freed the queues the controller still had | the controller is disabled, waited for, and its bus mastering turned off first |

The third review, of the fixes the lead had written alone, found five more:

| Defect | Fix |
|---|---|
| A thread whose last reference an interrupt handler dropped waited for the lock-owner sections, and never stopped waiting if the handler had interrupted one on its own CPU | the sections run with interrupts masked |
| The guarded access of the second review took only a sleeping thread; a stopped thread that was preempted before it slept made `PT_GETFPREGS` fail and a core dump lose its floating point notes | a thread that waits on a run queue off CPU is taken too (the switch takes the same lock) |
| A panic inside an NMI's report could not force the console's lock, and printed nothing | `panic` and `fatal_trap` clear the flag first |
| `nvme`: one exit of attach (no interrupt line) still skipped the turning off | it goes through it |
| `nvme`: detach, and a start that failed, cleared the enable and freed the queues without waiting or turning bus mastering off | they end as a failed attach does |

`nvme`'s failed attach has a test: `nvme_failed_attach_turns_the_controller_off` detaches
`nvme0`, makes the next attach fail after the enable, and reads back the controller's
configuration register and the function's PCI command register (enable clear, bus mastering
off); with the fix taken out it fails with `CC 0x460001`. `ptrace`'s second mutable reference
to a stopped thread's trap frame, open after the second review, is gone (the frame is copied
out and back through the pointer).

The fourth review read the third pass's fixes and additions: 4 defects, all in test code (two
in the first form of the mapping check below, two in the race test's handling of a party that
dies), and three unsound items, closed: an NMI's report that lands inside a look at a lock's
owner no longer drops what may be a thread's last reference; an NMI on a CPU that did not panic
prints nothing once a panic has begun; `mm::space::install` is an `unsafe fn` with its rule as
the contract. A fifth review read what those fixes changed: three more faults in the
test-kernel check (false alarms, each closed) and two in the NMI report (it could still drop
a last reference in two narrow cases; closed).

A sixth review (2026-12-03) read the change that closed two of the three interfaces then
open, and the new test of `panthor`'s detach: 2 defects in the change (write-back with no
memory had come to allocate; a page-sized array on the kernel stack in the firmware
framebuffer's copy) and 1 in the test, fixed; and it found no reference left over page memory
that others can change. A seventh read those fixes: no memory-safety defect, and one
regression (write-back with no memory failed where it should wait for the spare page), fixed.

Closed in the types since the fifth review:

| Was open | How it is closed |
|---|---|
| `PageOps::access` lent a `&mut [u8]` over a page that a write, or a store through a shared mapping, can change meanwhile | It hands out `vm::object::PageBytes`: an address and a length. Copies to and from it are assembly (`hal::mem::copy_shared`, or the copies to user addresses), so neither the rule for references nor the rule for racing reads applies to them. The same for the kernel's other copies of such pages (copy on write, `ptrace`, core dumps) |
| `sendfile` lent the network stack a `&[u8]` over the file's page | An mbuf that refers to pages gives them by address (`mbuf::Seg::Pages`), and the page is lent, as FreeBSD's is, under a hold of its own. For a time it sent a copy, which cost the `sendfile` benchmarks their bound; the eighth review (UNSAFE-REVIEW.md) read the change, and found a lent page freed under memory pressure, fixed |

`tests/user/sendrace.c` still races `sendfile` with `pwrite`, stores through a shared mapping
and `msync`, and a second file's truncation with reads, writes, mapped touches and `sendfile`
(48 MiB sent, every byte one the file held, on both architectures and on stock FreeBSD 15.1).

What stays open is a rule that the types do not carry. Each has a check:

| Open | What shows it is not a memory error |
|---|---|
| `Object::free_range`, `Evicted::free` and every other way an object frees a page rest on the rule that no page table maps it | Checked in every test kernel (`mm::mapped`): each frame has a count of the user page-table entries that map it, kept where an entry is written, replaced or removed and where an address space ends, and an object's page freed with a count is a panic. All kernel tests and user test programs pass under it on both architectures; with the unmap's clearing of the tables taken out it stops at once (`frame 0x83aa000 is freed while 1 user page-table entries map it`) |
| A leaked `sched::Current` lends a `&'static Thread` | A policy rule (`cargo xtask check`): outside the scheduler no line names the type or hands `sched::current()` to something that keeps or leaks it. A check of the idioms, not a proof |

Neither is a defect: no code breaks either rule, and the list below has no open memory-safety
item.

`panthor`'s detach with a file of its render node open has a test off the board
(`panthor_detaches_under_an_open_file`, arm64): a test bus gives the driver RAM for its two
register windows, a cascaded interrupt domain, a clock and a power domain; the driver attaches,
a file is opened, the device is detached, and the test checks that the ranges granted are back,
that late requests fail, and that no byte of the window changes for them or for the close.
With the fix taken out it fails with `panthor0 leaked grants`.

On the Orange Pi 6 Plus itself (2026-12-03, the kernel of `810eb380` with the fix below): the
Mali driver attached and started the GPU's firmware (interface 3.13.0), and was detached twice
with `devctl detach panthor0`. Once with an idle file of its render node held open, and once
while a program was rendering on it (`gl_frames` with a texture upload each frame, some 12,000
frames in). Both times the detach returned, the firmware was stopped, the node was gone, no
`detach left N grant(s) outstanding` line was logged, the program's next request failed with
`ENODEV`, and the system stayed up through the program's later requests, its end and the
close; `devctl attach '\_SB_.GPU_'` brought the driver back between the two.

That run found a defect of the review's own making. The first review's fix for the firmware
call of `sky1_pd` (refuse a shared-memory window that overlaps RAM) refused the board's real
window, `0x84380000`, which lies in memory the firmware's map gives to the firmware but which
the direct map covers: `sky1_pd0` did not attach, and with it nothing that needs a power
domain, the GPU among them. No test off the board has that agent. Fixed: the call is refused
only for memory that is the kernel's to use (free, the kernel, the loader's data, the log
ring, reclaimable ACPI tables, persistent memory), a refusal is logged, and
`the_scmi_window_may_be_the_firmwares_memory_but_not_ours` checks both sides against the
machine's map.

The board's `sysctl`s were read again under its FreeBSD the same day
(`tests/corpus/opi6p/freebsd/sysctl-mitigations.txt`): as the capture of 2026-11-09 has them
(§3).

### Seen before P11.5

| Defect | Memory-safety bug? |
|---|---|
| `panthor` and `sky1_gpt0` leave a grant outstanding at shutdown; a debug kernel panics on it | No, and fixed. A grant is an owned handle (`MmioGrant`, `IoGrant`, `IrqLine`, `sys/bus/src/driver.rs`): the mapping and the claim are taken down only in the handle's own drop, so one that outlives detach keeps its mapping valid and its range claimed; detach frees only the driver's instance, to which nothing but the removed interrupt handlers pointed. Both drivers forbid `unsafe`. The cause in both was a sysctl of the device whose closure held the registers and was removed after the count: fixed in `ccb63af8` (the bus removes a device's sysctls before it counts). `panthor` had a second way: a DRM file still open at detach kept the registers through the card. Fixed in P11.5 as `sky1-dp` did it: the driver gives the register window back when it stops, and a late request gets `ENODEV`. Tested off the board (`panthor_detaches_under_an_open_file`, which fails without the fix) and on it (2026-12-03: detached with an idle file open and under a rendering program; no grant left) |
| arm64 in QEMU: an external abort during a `virtio` device's reset, once | No: QEMU's. QEMU 10.1 and 10.2 can send a guest's device access to the wrong device (BUILD-AND-TEST.md §6, with the cause read from QEMU's source and a dump of one case). Looked for again on QEMU 11: none in 20 forced runs on 11.1.2 and 10 on 11.1.3 (2026-11-30, 2026-12-02), two full arm64 boot tiers, and 45 more boots on 11.1.3 for this list (2026-12-02: every device attached, no abort, no panic) |
| arm64 in QEMU: `nvme0: attach failed: controller fatal status`, three times on one day | The failure itself: not reproduced, and seen only under QEMU 10.2 as the controller was being set up beside another PCI function, which is what that QEMU's defect produces. In the 45 boots on 11.1.3 above `nvme0` attached 45 times. What the failure did in the driver was read for this list, and that was a memory-safety defect, now fixed: an attach that failed after enabling the controller (this exit, a failed identify, no memory) returned with the controller still enabled, or disabled but not waited for, and freed the queues it had been given. Every such exit now disables the controller, waits, and turns bus mastering off before the memory goes back (`give_up`, as FreeBSD's failed attach does). The failing exits have no test: nothing here makes QEMU's controller fail its start |
| The Orange Pi 6 Plus does not come back from a reboot, four times in about 140 | No. Also from stock FreeBSD, after the system has shut down and called the firmware (PSCI `SYSTEM_RESET`): compat-deviations, "Defects seen once and not reproduced" |
| The X870E stayed dark after one reboot at the end of a benchmark run, once | Unknown cause, no log, not seen in the reboots since; the same record applies. Nothing shows a memory-safety bug, and nothing can: a next sighting needs the persistent log |
| arm64: the kernel stack ran out in a read-write mount of a journaled UFS, once (2026-12-03, `ufs_disk_has_one_mount`, an interrupt taken at the mount's deepest point) | No: the guard page below every kernel stack took it as a fatal trap, and frames larger than a page probe each page on both architectures (read in the disassembly), so no frame steps over the guard. Fixed: `UfsFs::mount` and `make_writable` kept the file system and a copy of the superblock by value above the journal's start (3,456 and 3,712 bytes of a 16 KiB stack); the mount's parts are now functions of their own and the copy is on the heap (80 and 1,088 bytes) |
| `panthor` takes two locks in an order the lock-order checker reports | No: a possible deadlock, not a memory error. Open as a driver defect |
| The first `swaymsg output enable` after a disable fails (amd and komeda) | No: an error return |

No open item is a memory-safety bug.
