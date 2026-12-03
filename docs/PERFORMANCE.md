# Performance

The rule ([ADR-0011](adr/0011-performance-parity.md), as amended by
[ADR-0014](adr/0014-performance-parity-per-component.md)): each component a phase's suite measures
is, overall, **no more than 2% slower** than stock FreeBSD 15.1 on the same machine and
configuration. The goal is to be faster. This document defines what is measured and how.

## 1. The bound

For each benchmark, normalize so that larger means slower (elapsed time, latency, or the inverse of
throughput). Then, for each component (a benchmark name's first part, or for file systems its
first two: `malloc`, `vm`, `fs.ufs`, `fs.tmpfs`):

```
ratio(b)        = median(AbyssBSD) / median(FreeBSD)        for each benchmark b
component ratio = geometric mean of ratio(b) over the component's benchmarks
pass  ⇔  component ratio ≤ 1.02
```

- Benchmarks are diagnostics: each report shows every benchmark's ratio with a 95% bootstrap
  confidence interval and a verdict (a ratio below 1.00 whose interval lies entirely below 1.00 is a
  win; one above 1.02 is reported as slower), but no single benchmark gates.
- Latency benchmarks report both p50 and p99.
- A benchmark that produces no number fails its component.
- A component's suite includes workload-level benchmarks (an archive extracted, a tree walked, a
  random I/O mix), not only microbenchmarks.

## 2. Baseline and fairness

The comparison must be like for like. Otherwise the number means nothing.

| Rule | Detail |
|---|---|
| Same machine, same configuration | Same host, VMM, firmware, vCPU count and pinning, memory size, and devices. Only the kernel (and, where it must differ, the loader) changes |
| Same userland | Identical FreeBSD 15.1 `base.txz` and identical benchmark binaries on both sides. From P4 on, benchmarks are unmodified FreeBSD binaries |
| Release builds | FreeBSD: the stock 15.1-RELEASE `GENERIC` kernel, which ships without `INVARIANTS` or `WITNESS`. AbyssBSD: `--release` with the runtime witness and debug assertions compiled out. A debug-vs-debug comparison may be added, but it never replaces this one |
| Same security posture | Speculative-execution mitigations, SMEP/SMAP/PAN, KASLR, and W^X match what FreeBSD enables by default on that CPU. A kernel that skips a mitigation FreeBSD applies is not being compared fairly |
| Same semantics | No winning by doing less. `fsync` reaches stable storage, the same TCP options are negotiated, page zeroing and ASLR stay on, and the same sysctl tunables (FreeBSD defaults) apply on both sides |
| Same state | Each benchmark declares cold or warm caches, and both sides are prepared the same way (fresh boot, or a fixed warm-up) |

## 3. Method

- **Interleave** runs (FreeBSD, AbyssBSD, FreeBSD, …) so drift in the host affects both sides
  equally. At least 10 runs per side. Microbenchmarks run enough inner iterations that one run
  lasts at least 1 second.
- **Noise rule.** If a benchmark's coefficient of variation on the FreeBSD side exceeds 1%, it cannot
  resolve 2%, so it does not count. The fix is to the benchmark (more iterations, pinning, an idle
  host), not a wider bound.
- **Hosts.** The build server runs nothing else during a gating perf run. vCPUs are pinned to host
  cores (`bhyve -p`, or `taskset` for QEMU/KVM), and P-cores and E-cores are never mixed in one VM.
  On physical machines, frequency scaling is left at firmware defaults on both sides. Turbo is not
  disabled, because that is how the machines are used.
- **Records.** Every run stores the raw samples, both kernels' revisions, the host and VMM
  configuration, and the CPU microcode version, so any result can be reproduced and re-analyzed.

## 4. Platforms

| Phases | amd64 | aarch64 |
|---|---|---|
| P2–P6 | **Gating:** bhyve on the build server (i7-12700KF, P-cores only) | Recorded, not gating: QEMU TCG on x86 says nothing reliable about real performance |
| P8 on | **Gating:** bhyve, and bare metal on the Ryzen 9 7900X / X870E | **Gating:** bare metal on the Orange Pi 6 Plus |

On bare metal, the baseline is FreeBSD 15.1-RELEASE on the same machine. If 15.1 cannot run on a
reference machine, the closest FreeBSD release that does is used, and the report names it. On the
X870E, the baseline install also lives only on the media NVMe (see
[CLAUDE.md](../CLAUDE.md) and [HARDWARE.md §5](HARDWARE.md#5-board-profile-amd64-ryzen-9-7900x--x870e-aorus-elite-wifi7)).
On the Orange Pi 6 Plus, the three core classes are measured separately (each benchmark pinned to
one class) as well as together.

## 5. Benchmark suites by phase

Suites are cumulative: each phase adds to the nightly set and nothing leaves it except by ADR.

Until P4 there is no userland to share, so benchmarks run inside the kernel. The FreeBSD side is our
own kernel module, `tests/perf/kbench`, which implements the same workload with FreeBSD's kernel
APIs (`malloc(9)`/`uma(9)`, `mtx(9)`, `kthread(9)`, `callout(9)`, and so on) and prints results in the
same format. It is test code that runs only on FreeBSD.

| Phase | Benchmarks |
|---|---|
| **P2** Core kernel | Context switch between two kernel threads (same CPU, cross CPU). Uncontended and contended mutex, rw, and sx lock/unlock, at 1, 2, 4, and 8 threads. Zone allocator alloc/free throughput (per-CPU cache hit, and cache miss), at 1 and 8 threads. Physical page alloc/free. Callout arm/cancel and timer-expiry latency. IPI round trip and TLB shootdown latency. Wakeup latency from sleep |
| **P3** Devices and storage | Interrupt latency (MSI-X to handler). Block read IOPS and p50/p99 latency through the virtio-blk and NVMe drivers at queue depth 1 and 32, 4 KiB random reads, measured in kernel on both sides. Sequential read bandwidth. AML: boot-time namespace load and `_STA`/`_CRS` evaluation on QEMU's tables |
| **P4** First userspace | First shared userspace benchmarks, as static FreeBSD binaries (`tests/perf/ubench`, built on the server): null syscall (`getpid`), `read`/`write` on `/dev/null` and `/dev/zero`, `fork`+`exit`+`wait4`, `execve` of a static binary, `vfork`+`execve`, page-fault cost (anonymous `mmap` touch, COW after `fork`), `mmap`/`munmap`, signal delivery and `sigreturn`, pipe ping-pong latency and bandwidth |
| **P5** VFS and file systems | `stat`/`open`/`close` (namecache hit and negative-entry hit), `getdirentries` on large directories, create/unlink/rename storms, sequential and random read/write on UFS2 (cold and warm cache), `fsync` latency, extracting a tree onto UFS2 and onto tmpfs (`base.txz`'s `/usr/share` and `/usr/include` as an uncompressed tar, so xz does not dominate), `find` over it, the fsx workload's runtime |
| **USB track** (before P6) | `vt` text output in bhyve against FreeBSD's `vt_efifb` with the same framebuffer and font: a large text file written to a visible window, a scrolling stream of short lines, a stream with frequent color changes, and output to a hidden window ([USB.md §10](USB.md#10-performance), [ADR-0015](adr/0015-usb-input-vt.md)). USB mass-storage throughput (BBB, sequential and random) is added on the physical machines at P6 |
| **P6** Multi-user | Six components ([MULTIUSER.md §16](MULTIUSER.md#16-performance), [ADR-0016](adr/0016-multi-user.md)): `boot` (kernel time from loader handoff to multi-user `login:`, and `rc` alone), `thr` (`_umtx_op` mutex and condvar contention through `libthr`, normal, PI, and process-shared; rwlocks; semaphores; thread create/join), `event` (`kqueue` and `poll`/`select` throughput), `unix` (UNIX-socket ping-pong, bandwidth, datagrams, `SCM_RIGHTS`, connect rate), `pty` (pty throughput), `exec` (dynamic `execve` with rtld startup, and a shell-heavy `rc.subr` workload). kyua suite wall time is recorded as a diagnostic. All earlier suites now also run on both physical machines |
| **P7** Networking | Three components ([NETWORKING.md §17](NETWORKING.md#17-performance), [ADR-0019](adr/0019-networking.md)), over loopback and virtio-net in bhyve with the build server as peer (the physical NICs from P8): `tcp` (`iperf3` throughput, one and four streams, each direction; request/response latency p50/p99 and connection-establishment rate; CPU cost per gigabit at a fixed rate), `udp` (`iperf3` UDP throughput, small-datagram rate), `sendfile` (from the page cache, plain and over kernel TLS). `iperf3` is the same package build on both systems |
| **P11** Self-hosting | Building AbyssBSD on AbyssBSD vs on FreeBSD on the same machine (`cargo xtask build --release --arch all`, clean and incremental). `make buildkernel` of FreeBSD. UFS2 SU+J metadata-heavy workloads. Swap-in/swap-out throughput under memory pressure. Idle power draw and wake latency on the physical machines, where measurable. The full cumulative suite on all gating platforms. Four components: `build`, `kbuild`, `fs.suj`, `swap` ([tests/perf/README.md](../tests/perf/README.md#suite-p11)) |

## 6. Tooling

`cargo xtask --remote perf [--suite p2|diag] [--runs N] [--prepare]` runs on the build server. It
boots each kernel in an identical bhyve VM (8 vCPUs pinned one per P-core, 2 GiB, the same
devices), alternating between the two kernels, for `N` runs each (default 10). It applies the rules
above, writes raw samples, console logs, host facts, and a report to
`~/abyss/ci/perf/<time>-<rev>/`, and exits non-zero if any benchmark exceeds the bound. It takes
CI's lock, so a perf run never overlaps a CI run. The workloads and the output format are specified
in [tests/perf/README.md](../tests/perf/README.md). The FreeBSD side is the 15.1-RELEASE VM image
with `kbench.ko` (built against the release's sources, both checked against the release's
published SHA-256 sums) loaded at boot from a second disk.

The FreeBSD guest boots with `vm.pmap.pti=0`. Stock FreeBSD on the bare i7-12700KF runs without
PTI, because the CPU reports itself immune to Meltdown (`RDCL_NO` in `IA32_ARCH_CAPABILITIES`).
bhyve does not pass that register through, so a default guest turns PTI on. Its `getpid` then
costs 240 ns against 67 ns on the host, and the comparison would break the same-security-posture
rule in the other direction. The guest prints `vm.pmap.pti`, `hw.ibrs_active`, and
`hw.mds_disable_state` into its console log before each run. PTI is the only mitigation whose
default the missing register changes.

Still planned: `--platform x870e|opi6p` (P8), and `--compare <rev>`, which compares two AbyssBSD
revisions with the same statistics to check a change before it lands.

## 7. Code layout

Where the kernel's functions lie in its image changes what the small cores measure. On the Orange
Pi's Cortex-A520s a first-level instruction-cache miss costs 75 to 145 cycles (they have no
second-level cache of their own; on its A720s a miss costs next to nothing), and how many misses
a system call takes depends on where the linker put its functions. The release kernel is one LTO
unit, so any change moves every function: the same source linked in three orders ran `dup` and
`close` in 840 to 985 ns on an A520, a byte through a UNIX socket in 2400 to 3500, with the
A720s' times unchanged.

Linking the profiled hot functions next to one another (lld's `--symbol-ordering-file`), grouped
by benchmark or clustered by caller and callee, was measured over the full suites and gave no
gain beyond noise on any core class (ROADMAP, Phase 9), so the kernel is linked as it comes.

What follows for measuring: a single little-core benchmark can move by tens of percent between
two kernels for no reason in the change itself. Judge a change there by its component over the
suites, or, where it is small, by instructions executed (PMU event `0x08`) rather than time.

## 8. What has cost time before

Causes found behind a gap, to look for first the next time one opens (ROADMAP, Phase 9):

- **A feature's lock or lookup on every call.** A short system call is some 70 ns, and an
  uncontended lock taken and dropped is 10 to 15 of them. What a call asks on its way in or out
  (has the process one thread, a limit, the file's offset, is anything pending) is read from an
  atomic the owner keeps up to date, and the work behind it is out of line. A single-process
  benchmark that moved is found by `git bisect run` over `--suite p4 --runs 1 --abyss-only`,
  about three minutes a step.
- **Structure copies on x86_64.** The kernel is built without SSE, and LLVM then copies anything
  over 64 bytes with `rep movsq`, whose start-up is some 30 cycles. `.cargo/config.toml` raises
  the limit for copies by plain moves to 128 bytes (`-max-store-memcpy=16`).
- **Wake-ups under a hypervisor.** Waking a halted CPU is an IPI, and in bhyve the sender pays
  some 5 µs for it, so a benchmark of two processes measures how many wake-ups a transfer
  takes. A pipe wakes the other side before a large copy, not after; a socket's waiter spins
  briefly when spinning has lately been answered.
- **Reading a profile.** Samples gather on the instruction after `sti`: that is the time spent
  with interrupts masked before it, not that instruction (after a wake-up from idle in bhyve,
  ticks delivered late and together). `--prof-cpu` names the CPU sampled, so
  the other process of a pair can be seen.
- **Counting the locks.** Where a path is level with FreeBSD's in design and still behind,
  count the locks it takes against FreeBSD's for the same call. An uncontended spin lock that
  masks interrupts is some 8 to 10 ns here (`pushfq`, `cli`, a locked exchange, `sti`), and
  one pipe event took twelve where FreeBSD takes four or five mutexes. The ways out were
  FreeBSD's own: a flag under a lock already held that says somebody waits (`KQ_SLEEP`,
  `PIPE_WANTR`), so the common case takes no second lock.
- **A slow wake-up under a lock is not always a cost.** Contended umtx operations wake their
  waiter under the chain's lock, and under a hypervisor that holds the lock for microseconds.
  Moving the wake-up past the unlock made the priority-inheritance mutex twenty to forty
  times slower: the threads that had been spinning for the lock went to sleep instead, and
  each then needed a wake-up of its own.
- **Measure both systems the same way before changing ours.** A profile of ours says where
  our time goes, not which of it FreeBSD does not spend. What found the last gaps: the same
  benchmark at other sizes (a `kevent` over 2, 10, and 100 pipes put the whole gap at two,
  so it was a path and not memory), and a count taken on both sides (sleeps an operation,
  from `getrusage`, showed both sleeping as often, so a wake-up cost us more). Each then
  pointed at a difference of design: where a knote's state is locked, what an idle CPU does
  before it halts, how large an allocator's per-CPU cache is.
- **Some benchmarks are faster for a slower kernel.** A contended mutex's throughput is
  highest when one thread keeps it: every hand-over costs more than the operation. A
  wake-up that got cheaper made these slower, and so did a cheaper system call, until the
  loser of a race for the mutex was made to hold off before trying again.
- **An allocator's per-CPU cache sets how soon a buffer comes back.** One CPU filling
  buffers that another frees gets them back through the cache; a small one returns them
  while they are still in the other CPU's cache.
- **A search repeated from the top.** A call often looks where the last one did (`mmap`, then
  `munmap` of the same pages). A sorted array searched afresh pays a cache line a probe;
  FreeBSD's structures often remember (a splay tree's root), and a remembered position
  checked against the entries themselves does the same for an array.
- After checking out an older revision for the server (a bisect), touch the tree's files before
  the next `--remote` run: rsync keeps their times and cargo then builds a mixture.
