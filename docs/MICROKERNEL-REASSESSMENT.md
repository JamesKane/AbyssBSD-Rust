# Microkernel reassessment

- Status: **Notes with measurements; no decision.** No ADR is changed by this file.
- Date: 2026-12-08, findings 2026-12-09
- Triggered by: Cortland's plan (`../cortland/docs/01-architecture.md` A.13) and VectraOS's Mali results.
- Touches: [ADR-0005](adr/0005-monolithic-static-kernel.md), [ADR-0011](adr/0011-performance-parity.md),
  [DRIVER-MODEL.md](DRIVER-MODEL.md) §1.2, §14, §15.

## Summary

The trigger was that VectraOS (a microkernel) scored well above AbyssBSD on the Orange Pi 6 Plus's Mali.
Measured on the board on 2026-12-09, with the same test setups as VectraOS's notes:

| Test | VectraOS | AbyssBSD now | Stock FreeBSD |
|---|---:|---:|---:|
| glmark2, windowed under Sway, 800x600, big cores | 4,838 | **4,830** | 3,064 (2026-11-26, AbyssBSD's earlier run) |
| vkmark, headless, 800x600, default scenes | 9,283 (8,055 after its own 12-06 work) | **about 8,400** (8,027-8,655) | 2,273 |

- The gap in section 3 was real when it was written, but it was FreeBSD's (Vulkan) and an older AbyssBSD
  build's (GL). With one `mmap`-placement fix (7.4) and a like-for-like run, AbyssBSD's in-kernel stack is
  level with VectraOS on GL and within the noise of VectraOS's own figures on Vulkan.
- The kernel's part of a Vulkan frame is small: the completion path is under 10 us of a 100-125 us frame,
  and the GPU runs at the same clocks (7.3).
- So the evidence does **not** support reversing ADR-0005. It does not prove the monolith is optimal;
  experiment 3 (section 4) is still the only one that isolates architecture.
- **Revisit trigger.** ADR-0005 stands. Cortland is taking the microkernel approach, so it will test the
  architecture on its own terms. If Cortland shows a benefit in isolation (fault containment, a smaller
  trusted base, driver restart, or performance at the 2% gate), this question is reopened and judged against
  that evidence. Until then no work here is planned for it.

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

*Superseded by the Summary: the 2,273 was stock FreeBSD, and the 3,064 predates the work in 7.4. Both rows are
kept as the figures the reassessment started from.*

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


## 7. Findings, 2026-12-09

### 7.1 Method, and a correction about the profiler

Board: Orange Pi 6 Plus (Mali-G720 MC10), AbyssBSD on the Samsung disk, 12 CPUs, Mesa 26.2.2 (Panfrost for
GL, `panvk` for Vulkan). Absolute figures come only from runs with **no profiler**.

The kernel sampling profiler (`abyss.prof`, a sample every 100 us per CPU with a call-chain walk) makes a
frame about 4x slower (`gl_frames`: 0.265 ms profiled, 0.067 ms not) and samples only where interrupts are
enabled, so time inside a lock's interrupt-off section is charged to the instruction that re-enables them
(`msr DAIFClr`). Its output is therefore a ranking of leads, never a share: an earlier version of these
notes read "the kernel is 62% of a frame" from it, and that is withdrawn.

### 7.2 What the profile did show: the ranking, and where it led

`gl_frames` (800x600 clear and draw, `glFinish` each frame) makes about 22 system calls a frame: 15 `ioctl`,
2 `mmap`, 2 `munmap`, 1 `close`, 2 `_umtx_op`. By profiler rank (not share) the kernel's largest groups
were the memory map (`mmap` placement, `munmap`, faults), then DRM/panthor/syncobj work, then system call
and `ioctl` entry. The single largest function was `VmMap::first_fit`: `mmap` without an address took the
lowest gap from the mapping base by walking entries one by one (334 entries in a render process, 123 of
them guard pages), where FreeBSD's `vm_map_findspace` is O(log n) with each entry's widest gap kept.

### 7.3 Vulkan: `vkmark` on AbyssBSD, and where the time goes

Section 3's 2,273 was stock FreeBSD with the ported `panthor`, so AbyssBSD's own `vkmark` had not been
run. Now: Mesa 26.2.2 `panvk` built on the board (`sys/sysmacros.h` the only source change;
`-Dvulkan-drivers=panfrost -Dllvm=enabled -Dmesa-clc=enabled`, `PKG_CONFIG_PATH=/usr/local/llvm19/libdata/pkgconfig`),
`vkmark` 2025.01 with `assimp` and `minizip` from the FreeBSD 15 aarch64 packages, kernel at `f3f0dba5`:
`vkmark --winsys headless -s 800x600`.

| Run | Score |
|---|---:|
| unpinned | 8,593, 8,027, 8,655 |
| big cores (CPUs 0-1, 6-11) | 8,580, 8,282 |

Per scene 5,900-11,100 frames a second; slowest `effect2d` blur (5,865) and `shading` cel and phong (6,700).

Counter stamps at the doorbell write, interrupt filter, interrupt thread, `wake_all` and the waiter running
(4,000 waits each; they cost a few percent: 7,857 with, about 8,400 without):

| Step | Per wait |
|---|---:|
| doorbell to interrupt filter (the GPU running the job) | 65-97 us |
| filter to interrupt thread running | 2.3 us |
| interrupt thread to `wake_all` | 3.9-4.3 us |
| `wake_all` to the waiter running | 1.9-2.4 us |
| `GROUP_SUBMIT` ioctl, whole | 20-48 us |

- The wake path is about 8.5 us of a 100-125 us frame (7%), most of it two scheduler hops a microkernel's IPC
  would also pay. The GPU's own run is about 80% of the frame.
- The GPU core clock is 900 MHz and the shader stacks 1 GHz (read at attach), the same as VectraOS's notes.
- VectraOS's reference moves: 9,283 at its first merge, 8,884 on 11-27, 8,055 after its 12-06 conformance
  work (with `cube` and `clear` halved). Against 8,055 AbyssBSD is ahead; against 9,283 it is 9% behind.
  VectraOS's own spread is as large as that gap.

What is left to compare is the GPU's own 65-97 us (Mesa's `panvk` shader output against VectraOS's own
compiler), which is not a kernel question.

### 7.4 Fix: `mmap` placement (`f3f0dba5`)

Each map chunk (32 entries) now keeps its widest hole, invalidated by any mutable access and recomputed when a
search needs it; `first_fit` steps over a chunk whose widest hole is under the request (`sys/vm/src/map.rs`,
`map/entries.rs`; a random test compares it with a search of every entry). Without the profiler, same board,
kernel before (`ed83737a`) against after:

| | before | after |
|---|---:|---:|
| `gl_frames`, 20,000 frames (3 runs) | 1,378 / 1,380 / 1,385 ms | 1,352 / 1,330 / 1,349 ms (2.7% faster) |
| `gl_frames upload`, 10,000 frames | 2,393 ms | 2,301 ms (3.9% faster) |
| `glmark2` offscreen score | 6,133 | 6,331 (3.2% higher) |

Like-for-like with section 3 (windowed under Sway, 800x600, big cores, after the fix): **4,830** against
VectraOS's 4,838 and the earlier 3,064. Not separated: how much of 3,064 to 4,830 is work since 2026-11-26
and how much is a difference in how that reference run was made (its commit and settings are not recorded).

What is left of `first_fit` is the partial first chunk, searched entry by entry from the mapping base; the
memory-map group's next costs are `unmap_locked`, `Entries::locate` and faults.

### 7.5 Other candidate fixes (not done; pursue only if a measurement supports them)

1. Per-ioctl cost: stack-allocate the argument buffer for small ioctls and skip `ensure_booted`'s lock with an
   atomic flag. A first attempt was reverted (`02582162`) unmeasured; a plain DRM ioctl costs about 0.3 us here,
   so it is unlikely to matter.
2. Wake path: wake the waiter before the firmware bookkeeping and outside the core lock; arm the wait timer only
   when a deadline is near. At 8.5 us a frame, at most a few percent.
3. `GROUP_SUBMIT` blocks in the ioctl on each job's in-fences; VectraOS passes them to its service. Same size.
4. Mesa's own per-frame `mmap`/`munmap`/`close` (2+2+1) is the same on FreeBSD; cheap kernel calls are the lever.

## 8. Next steps

1. A stock-FreeBSD frame time: the board's `panthor.ko` and `komeda.ko` load only into the debug
   (`GENERIC-HMP-IOMMU`) kernel (`__mtx_assert`), so a FreeBSD baseline carries WITNESS until they are rebuilt
   for the no-debug kernel. `kbench p2` already shows the system calls within the gate.
2. If the 9% Vulkan gap is worth pursuing: compare `panvk`'s shader output and render-target handling with
   VectraOS's, on the GPU's 65-97 us.
3. Decide whether experiment 3 (same stack, other kernel) is worth building; then write the ADR amendment, or
   record why not. The numbers above argue against needing it for performance.
