# Microkernel reassessment: draft notes

- Status: **Draft notes, not a decision.** No ADR is changed by this file.
- Date: 2026-12-08
- Triggered by: Cortland's plan (`../cortland/docs/01-architecture.md` A.13) and VectraOS's Mali results.
- Touches: [ADR-0005](adr/0005-monolithic-static-kernel.md), [ADR-0011](adr/0011-performance-parity.md),
  [DRIVER-MODEL.md](DRIVER-MODEL.md) §1.2, §14, §15.

## 1. The owner's position

ADR-0005 (monolithic, static) was a judgment call made on 2026-10-17, before any code existed. It
was not driven by a measurement or an experiment on this code base. VectraOS, a microkernel, beats
the AbyssBSD stack on the Orange Pi's Mali. The decision should be reopened on evidence.

## 2. What ADR-0005 and the driver model actually rest on

| Claim | Source | Is it an experiment on our code? |
|---|---|---|
| Microkernels "put FreeBSD-compatible performance and semantics (VM/VFS/socket coupling) at risk" | ADR-0005 context | No. Stated, not measured. |
| Thread hop or channel per driver call: +50-150% CPU | Fuchsia RFC-0126 (DRIVER-MODEL-SURVEY §13.4) | No. Another system. |
| Domain crossing per I/O, unbatched: 29.5 to 5.3 Mpps | RedLeaf | No. Research kernel, unbatched. |
| User-space driver with a serial queue: about 12% | One Apple forum report | No. Anecdote. |
| Dynamic IOMMU map/unmap per I/O: up to 8.3% | Asterinas | No, and it applies to a monolith too. |

Fair reading: the figures are real, but each measures a design that crosses a boundary per
operation, unbatched. None measures a design that batches over shared-memory rings, which is how
Cortland's `Link`/`Stream` and VectraOS's rings work ("nodes for control, rings for bulk"). The
ADR rejects the worst-case microkernel, not the best-case one. Neither side has an experiment.

## 3. What the VectraOS evidence shows (from `VectraOS/docs/boards/orangepi-6-plus/{gl,vk}.md`)

Same board (Orange Pi 6 Plus, Mali-G720 MC10), 800x600, nothing else on the GPU.

| Test | VectraOS | AbyssBSD / FreeBSD | Ratio |
|---|---:|---:|---:|
| vkmark headless, score (vs FreeBSD 16-CURRENT, AbyssBSD's `panthor` port, Mesa 26.2.2 panvk) | 9283 | 2273 | 4.1 |
| glmark2 GL score (vs AbyssBSD Panfrost reference, 2026-11-26) | 4838 | 3064 | 1.58 |

Where VectraOS loses (gl.md, early run): light scenes have a floor of about 0.31 ms a frame against
Panfrost's 0.18-0.21 ms: about 48 us of CPU before the GPU starts and 25 us to wake the waiting
thread. It wins the heavy scenes (phong, cel, high-poly, buffer).

### What the evidence does not show

Every row compares **two whole graphics stacks**, not two kernels:

- VectraOS uses its own GPU driver and shader compiler, its own write-back and render-target
  handling, and its own compositor (Radharc). AbyssBSD uses Mesa (Panfrost, panvk) over a ported
  Linux `panthor`.
- Its notes themselves split the cause by scene: render-target compression (AFBC against
  uncompressed write-back), per-pass cost, per-draw CPU cost, and compiler output.
- The comparison with Ubuntu's panvk in the same notes says the "split is not one cause".
- Nobody has put the same GPU stack on both kernels.

So the supported statement is: **a microkernel can run Mali faster than our stack, so "a
microkernel is too slow for GPU" is false as a general claim.** The unsupported one is "our gap is
caused by the monolithic kernel".

### Language is a third variable

VectraOS is written in Embedded Swift 6.4 with C23 where Swift cannot reach (its CLAUDE.md). The
common belief is that Swift is slower than C, C++ or Rust. If that is right, VectraOS leads in
spite of its language, and the lead comes from design (kernel structure, driver, submit path,
compositor), not from language. That is a reason to take the result seriously, and it also means
the three variables (kernel architecture, GPU stack, language) all differ at once. **We have not
measured Swift against Rust here, and the belief is the common view, not a result.** A bench round
is wanted, later, before any decision leans on it.

Planned later (not started): a small kernel-shaped bench set (ring submit/complete, lock and wake,
page-table walk, memcpy and checksum loops, a few driver register sequences) built in Rust and in
Embedded Swift on the same board, to price the language separately from the architecture. Until it
exists, the notes treat language as unknown, not as a factor in either direction.

## 4. How to find out (cheap first)

1. **Kernel share of a frame (hours, no new code).** On the board's AbyssBSD run `glmark2` and
   `vkmark` with the PMU and a kernel profiler (recipes in the `opi6p-ctxsw-cross-profile` notes).
   Report the share of time in the kernel, in ioctl and syscall entry, in context switches, and in
   waits for the GPU. If the kernel is under about 5% of a frame, the architecture cannot explain a
   4x gap, and the gap is in the stack. If it is 30%, it is a lead.
2. **Frame-floor breakdown.** The 48 us CPU + 25 us wake floor on VectraOS's side and the same
   split on ours: submit path, fence/wait path, wake latency. This is a comparison of two paths,
   not of two architectures, and tells which design choice to copy regardless of kernel type.
3. **Same stack, other kernel (days to weeks).** Run one of ours on the other: our `panthor`
   command-stream logic as a user-space driver behind a grant proxy (§5, Tier 1), with Mesa
   unchanged, against the in-kernel `panthor`. This is the only experiment that isolates the
   kernel architecture. It needs a GPU driver that already works, which we have.
4. **Boundary microbenchmarks.** Round-trip and batched ring costs on VectraOS or Cortland
   hardware paths against a FreeBSD ioctl. This gives the per-crossing constants for a model of the
   2% gate (ADR-0011).

## 5. Size, from the survey (Rust lines, `wc -l`; order of magnitude)

| Tier | Scope | Size |
|---|---|---|
| 0 | Nothing: Cortland consumes our crates as donors | days |
| 1 | Grant-proxy seam for low-rate drivers (HID, UART, GPIO, I2C, RTC, watchdog, monitoring): DRIVER-MODEL §14 | about 8-10k driver lines + proxy and one protocol; one phase |
| 1b | Same seam used for the GPU command path (experiment 3) | `drivers/gpu/arm/panthor` ~10k lines plus the proxy; the largest unknown is DMA and IOMMU mapping cost |
| 2 | Loadable modules (ADR-0021) | already planned; independent |
| 3 | Split `kernel/src` into mechanism core and in-kernel servers behind traits | ~95k lines restructured; no isolation gain |
| 4 | Full Cortland model | ~280k lines re-homed or rewritten, a new OS |

Totals: about 516k lines; `drivers/` 116k, `platform/` 7k, `sys/*` about 160k, `kernel/src` 95k,
`arch`+`boot`+`lib` 134k. The driver crates are all `forbid(unsafe_code)` and see hardware only
through grants, which is what makes Tier 1 plausible.

## 6. Open questions for the owner

- What would count as evidence to reverse ADR-0005? Proposed: experiment 3 shows an out-of-kernel
  GPU command path within the 2% gate on `p5`-style frame benchmarks, or experiment 1 shows the
  kernel carries a large share of the Mali gap.
- Is the ABI target still FreeBSD 15.x (ADR-0004) if the kernel split? A split behind the FreeBSD
  syscall surface is possible; the cost is the VM/VFS/socket coupling ADR-0005 named. Cortland
  avoids it only by changing the ABI.
- Does the per-component 2% gate (ADR-0014) apply to an out-of-kernel path before it is the
  default? Proposed: yes, per component, measured as now.
- If the gap is the stack and not the kernel: do we adopt VectraOS's techniques (render-target
  compression, write-back handling, the submit path) inside the monolith? That needs no ADR change.

## 7. Findings, 2026-12-09 (experiments 1 and 2)

> **Correction, same day (read first).** The profile in 7.1 and the "after" column in 7.5 were taken with the
> kernel sampling profiler on, which is itself a large cost: a sample every 100 us on each of 12 CPUs, each
> with a call-chain walk. With it off, the same `gl_frames` runs at **0.067 ms a frame, not 0.265** (4x
> faster), and `glmark2` offscreen scores 6,100-6,300. So the absolute frame times, the "96% busy" and the
> "kernel is 62%" in 7.1 describe the profiled run and **must not be read as the kernel's share of an
> unprofiled frame**. The profiler also samples only where interrupts are enabled, so the time spent inside
> a lock's interrupt-off section is charged to the instruction that re-enables them (`msr DAIFClr`): the
> self-time of `ioctl_file`, `ioctl_cx` and similar thin functions is that, not their own work. What stands:
> the order in which functions rank is a lead, not a measurement; the `mmap` placement fix is real, and
> measured without the profiler in 7.5. The conclusion in 7.3 is withdrawn until the share is measured with a
> method that does not perturb the run (counter stamps in the kernel, or the hardware counters).

### 7.1 Experiment 1: the kernel's share of a frame (Orange Pi, AbyssBSD, kernel profiler)

Setup: main at `ed83737a`, release kernel, `abyss.prof` (a sample every 100 us on each CPU, user time one
bucket), the user's own `tests/graphics/panthor/gl_frames` (an 800x600 clear and draw, `glFinish` each
frame, no display) on the render node, Mesa 26.2.2 Panfrost, 12 CPUs. Reports are bracketed by
`echo "kbench NAME" > /dev/console`. The stock FreeBSD kernel could not be profiled the same way (see
7.3).

| Run | Frame (wall) | Render thread busy | Kernel share of busy time |
|---|---:|---:|---:|
| `gl_frames` 30,000 frames | 0.278 ms (0.291 at the end) | 96% of one CPU | 62% (user 38%) |
| `gl_frames upload` 20,000 frames | 0.95 ms | 95% | 58% |
| glmark2 `build`, 10 s (0.244 ms a frame, 4,093 FPS) | 0.244 ms | about 0.95 CPUs over all threads | 60% |

Reading: a frame is CPU-bound, not GPU-bound (the thread does not wait for the GPU; the GPU's 0.12 ms
overlaps the CPU work), and **the kernel is about 0.17 ms of the 0.28 ms**, far above the "30% is a lead"
mark in section 4. Per frame the process makes about 22 system calls (`truss -c`, 3,000 frames): 15
`ioctl`, 2 `mmap`, 2 `munmap`, 1 `close`, 2 `_umtx_op`.

Where the kernel's time goes (top 40 functions, grouped; share of all busy samples):

| Group | `gl_frames` | `gl_frames upload` |
|---|---:|---:|
| Memory map: `mmap` placement, `munmap`, faults | 17.6% (about 52 us a frame) | 22.1% |
| DRM, panthor, syncobj (`find`, `add_point`, `wait`, job fences, interrupt thread) | 14.5% | 9.9% |
| System call entry and `ioctl` dispatch | 9.6% | 8.2% |
| Heap allocation and `memcpy` | 5.4% | 4.9% |
| Scheduler, interrupt, wait | 4.4% | 3.0% |
| DMA cache maintenance, IOMMU invalidate | 1.6% | 0.9% |

The largest single function is `VmMap::first_fit` (6.1%; 4.9% with upload): about 9 us for each of the
60,000 `mmap` calls of the 30,000-frame run. `mmap` without an address places the mapping at the lowest
free gap from the mapping base (`kernel/src/syscall/mem.rs`, `Process::mmap_base`), and `first_fit`
(`sys/vm/src/map.rs`) walks the entries one by one until a gap fits. A render process has 334 entries (123
of them guard pages), so a call visits hundreds. FreeBSD's `vm_map_findspace` finds the gap in
O(log n) with each entry's largest free gap kept in the tree. `munmap` (`unmap_locked`, 4.1%) is the next.

### 7.2 Experiment 2: the submit and wake path read against VectraOS (nothing run on VectraOS)

- Submit, ours: `ioctl` entry allocates the argument buffer and copies in; `ensure_booted` takes the core
  lock before every driver ioctl; per submission two `Vec`s, three to four `BTreeMap` lookups, one
  `Arc<JobFence>`; one doorbell write, no firmware mailbox on the fast path (`panthor` `render.rs:367`,
  `work.rs:852`). By reading about 1-3 us, which the profile (the ioctl, syncobj and panthor groups above:
  about 25% of busy time over 15 ioctls) says is an underestimate: those are the number to look at.
- Wake, ours: interrupt filter masks the block, the interrupt controller masks the line, a threaded handler
  takes the core lock, walks the command-stream group slots, touches firmware shared memory, then
  `wake_all` runs with the lock still held; the waiter was parked through a timer armed and cancelled for
  each wait. Two thread hops, as on VectraOS. `GROUP_SUBMIT` also blocks in the kernel on each job's
  in-fences; VectraOS passes the waits to its service and never sleeps for them.
- VectraOS's 48 us of CPU before the GPU starts and 25 us to wake are client-visible figures, not
  broken down into recording, IPC, service work and doorbell. VectraOS crosses a process boundary on submit
  and on completion, and still has that floor. This is not evidence that its architecture is cheaper at the
  boundary; it is evidence that its path has less work in it.

### 7.3 What this says about the question

- The kernel is not a small part of a frame here: 60% of the CPU time is in it. The Mali gap cannot be
  said to be "in the stack, not the kernel".
- The biggest costs are **in our monolith's own paths, not in its structure**: an O(n) placement search, a
  per-ioctl allocate-and-copy and a global lock, per-submit `Vec`s and map lookups, and a locked wake path.
  A microkernel would pay the same work and add a crossing; none of these is removed by splitting it.
- So the evidence so far argues for fixing those paths first (they are needed by experiment 3 as well), and
  does not yet support reversing ADR-0005. It does not rule out a gain from the split, because experiment 3
  is still the only one that isolates architecture.
- Stock FreeBSD on the same board was not measured: the board's `panthor.ko` and `komeda.ko` are built for
  the debug (`GENERIC-HMP-IOMMU`) kernel and do not load into the no-debug one (`__mtx_assert`), so a
  FreeBSD frame time would carry WITNESS. A stock baseline needs the modules rebuilt for the no-debug
  kernel; `kbench p2` already compares the system calls themselves (`mmap`, `munmap`, `ioctl` cost) and
  stays within the gate.

### 7.4 Candidate fixes, from the largest

1. `mmap` placement: keep each map chunk's largest gap and skip chunks that cannot hold the request
   (`sys/vm/src/map.rs`, `map/entries.rs`; chunks hold 32 entries). Expected: most of the 17.6%.
2. Per-ioctl cost: pool or stack-allocate the argument buffer for small ioctls; drop `ensure_booted`'s
   lock for an atomic flag; keep the group by pointer in the file; no `Vec` per submission.
3. Wake path: wake the waiter before the firmware bookkeeping, and not under the core lock; arm the wait
   timer only when a deadline is near.
4. `GROUP_SUBMIT` should hand waits to the driver's pending list, not sleep in the ioctl.
5. Mesa's per-frame `mmap`/`munmap`/`close` of its own buffers (2+2+1 a frame) is Mesa's: the same on
   FreeBSD; a kernel that makes each cheap is the lever.

### 7.4a Vulkan: `vkmark` on AbyssBSD (2026-12-09)

Section 3's 2,273 is stock FreeBSD 16-CURRENT with the ported `panthor`, not AbyssBSD, so AbyssBSD's own
`vkmark` had never been measured. Now it is: Mesa 26.2.2 `panvk` built on the board (FreeBSD side, the
`sys/sysmacros.h` include the only source change; `-Dvulkan-drivers=panfrost -Dllvm=enabled -Dmesa-clc=enabled`,
`PKG_CONFIG_PATH=/usr/local/llvm19/libdata/pkgconfig`, 1,028 steps, about 25 minutes), `vkmark` 2025.01 and
its two missing libraries (`assimp`, `minizip`) unpacked from the FreeBSD 15 aarch64 packages, then, on
AbyssBSD (main at `f3f0dba5`, profiler off): `vkmark --winsys headless -s 800x600`, the default scene list,
as VectraOS's `esp-board-vkmark` runs it.

| Run | Score |
|---|---:|
| unpinned | 8,593, 8,027, 8,655 |
| big cores (CPUs 0-1, 6-11) | 8,580, 8,282 |
| VectraOS (section 3) | 9,283 |
| stock FreeBSD with the ported `panthor` (section 3) | 2,273 |

AbyssBSD is within about 9% of VectraOS (runs differ by up to 8% among themselves) and 3.7 times stock
FreeBSD's. The 4.1 gap of section 3 was FreeBSD's, not ours. Per scene we sit at 5,900-11,100 frames a
second; the slowest are `effect2d` blur (5,865) and `shading` cel and phong (6,700).

**So on both GL (4,830 against 4,838) and Vulkan (about 8,400 against 9,283), AbyssBSD's in-kernel stack is
at or close to the microkernel's.** The evidence that triggered this reassessment does not hold for our
kernel as it is now. What remains is VectraOS's small lead on the Vulkan scores, about 9%, in a test whose
spread is 8%.

### 7.4b Vulkan: where the last 9% could be (2026-12-09)

Two checks, both on the board, main at `f3f0dba5` plus temporary stamps (removed again, not committed):

- **The GPU clock is the same.** AbyssBSD runs the core clock at 900 MHz and the shader stacks at 1 GHz
  (read at attach); VectraOS's notes give the same two figures. So the GPU runs equally fast.
- **The kernel's part of a frame is small.** Stamps at the doorbell write, the interrupt filter, the
  interrupt thread, `wake_all` and the waiter running again, averaged over 4,000 waits, headless `vkmark`
  (stamps cost a few percent: 7,857 with them against about 8,400 without):

| Step | Per wait |
|---|---:|
| doorbell to interrupt filter (the GPU running the job) | 65-97 us |
| filter to interrupt thread running | 2.3 us |
| interrupt thread to `wake_all` | 3.9-4.3 us |
| `wake_all` to the waiter running | 1.9-2.4 us |
| `GROUP_SUBMIT` ioctl, whole | 20-48 us |

  The wake path is about 8.5 us in a frame of 100-125 us, 7% at most, and most of that is two scheduler
  hops that a microkernel's IPC would also pay. The GPU's own time is 80% of a frame.

- **VectraOS's reference is not constant.** Its own notes show 9,283 at the first merge and 8,055 after its
  conformance work (2026-12-06), with `cube` and `clear` halved, and 8,884 on 11-27 from a different
  build. Against 8,055 AbyssBSD's 8,400 is ahead; against 9,283 it is 9% behind. The spread between
  VectraOS's own builds is as large as the gap.

So there is no kernel cost left that explains a Vulkan gap: the GPU runs the same clocks, the
completion path is under 10 us of a frame, and the other side's figure moves by more than the difference.
The part left to compare would be the GPU's 65-97 us itself (shader code and memory attributes of the
two compilers' output), which is Mesa's `panvk` against VectraOS's own compiler, not the kernel.

### 7.5 Fix 1 done (`f3f0dba5`): `mmap` placement

**Measured without the profiler (the figures that count):** the same board, `gl_frames` 20,000 frames three
runs each, then `upload` 10,000 frames and the full `glmark2` offscreen (800x600, render node), the kernel
before the fix (`ed83737a`) against after (`f3f0dba5`):

| | before | after |
|---|---:|---:|
| `gl_frames` 20,000 frames | 1,378 / 1,380 / 1,385 ms | 1,352 / 1,330 / 1,349 ms (2.7% faster) |
| `gl_frames upload`, 10,000 frames | 2,393 ms | 2,301 ms (3.9% faster) |
| `glmark2` score | 6,133 | 6,331 (3.2% higher) |

**Like-for-like with section 3 (2026-12-09):** the full `glmark2` windowed under Sway at 800x600 on the big
cores (CPUs 0-1 and 6-11), as the reference run, with the kernel after the fix (`f3f0dba5`) and no profiler:
**score 4,830**. Section 3's rows read 4,838 for VectraOS and 3,064 for "AbyssBSD Panfrost, 2026-11-26". So
on this test AbyssBSD is now within 0.2% of VectraOS (the 1.58 ratio in the table is gone), and 1.58 times
its own figure of two weeks ago. Not yet separated: how much of the 3,064 to 4,830 is the work since
2026-11-26, and how much is a difference in how that reference run was made (its commit and settings are not
recorded here). The Vulkan row (vkmark 9,283 against 2,273) is a separate measurement and is not touched by
this one.

The profiled table below overstates the gain (5.5%) because the run it came from was 4x slower.
`glmark2` offscreen here is not the 3,064 / 4,838 of section 3: that reference was windowed, under Sway, on
the big cores. A like-for-like run is the next measurement.


Each map chunk now keeps the widest hole between its entries (invalidated by any mutable access, worked out
again when a search needs it), and `first_fit` steps over a chunk whose widest hole is under the request
(`sys/vm/src/map.rs`, `map/entries.rs`; a random test compares it with a search of every entry). Same board,
same `gl_frames`, the earlier kernel against this one:

| | before | after |
|---|---:|---:|
| `VmMap::first_fit` samples (30,000 frames) | 5,419 (6.1% of busy) | 1,307 (1.5%) |
| memory-map group | 15,556 samples | 11,804 |
| 30,000 frames, wall | 8,348 ms | 7,886 ms (5.5% faster) |
| last 100 frames | 0.291 ms | 0.265 ms |
| `upload`, 20,000 frames | 19,009 ms | 18,655 ms (1.9% faster) |

What is left of `first_fit` is the partial first chunk, searched entry by entry from the mapping base.
The memory-map group is still the second largest: `unmap_locked` (4.8%), `Entries::locate` (1.9%), faults.

## 8. Next steps

1. Item 1 of 7.4 is done (7.5). Next: items 2-4, and `unmap_locked`.
2. Time the phases of the wake path with the counter stamps (submit to doorbell, doorbell to interrupt,
   interrupt to `wake_all`, `wake_all` to the thread running).
3. Rebuild `panthor` and `komeda` for the no-debug FreeBSD kernel to have a stock frame time.
4. After 1-3, decide whether experiment 3 is worth building. Then write the ADR amendment, or record why not.
