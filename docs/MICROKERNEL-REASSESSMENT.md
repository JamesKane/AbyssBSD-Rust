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

## 7. Next steps (nothing started)

1. Experiment 1 and 2 on the Orange Pi (ask first: the board is shared, per the notes).
2. A one-page reading of VectraOS's submit and wake path against `panthor` in `drivers/gpu/arm`.
3. After 1 and 2, decide whether experiment 3 is worth building. Then write the ADR amendment, or
   record why not.
