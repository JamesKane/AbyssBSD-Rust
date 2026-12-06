# ADR-0028: The X870E's P10 performance exit: `syscall` accepted, `p3` exempt

- Status: Accepted (the owner, 2026-11-29, the scope as written: P10's exit only)
- Date: 2026-11-29
- Amends: [ADR-0011](0011-performance-parity.md) and
  [ADR-0014](0014-performance-parity-per-component.md), for the X870E's P10 exit only

## Context

P10's exit is every suite so far within 2% of FreeBSD on the X870E, by component (ADR-0014). Two
things stand outside it.

**`syscall` in `p4`.** The component is one benchmark, `getpid`, so it gates as a single
microbenchmark does. With CPUs numbered as FreeBSD numbers them (2026-11-29, the kernel of
`8af1c03`), it measured 1.043: AbyssBSD's three runs 67.2, 67.2 and 60.8 ns, stock's 64.4, 64.1
and 64.6 (`tests/perf/x870e/results/2026-11-29-8af1c03-p4-p7-pinned3000.txt`). Earlier runs gave
1.008 to 1.083. AbyssBSD takes one of two levels, about 4% over stock or 6% under. Eight runs in one
later, unpinned boot agreed within 2%, so the level does not change from process to process. **The
cause is not known.**

The next run, on P10's final kernel, gave 0.967 (62.5, 65.2 and 59.2 ns against stock's 64.6, 64.1
and 71.0).

**`p3`.** The suite was written for the bhyve guests: it reads `vtbd1` and `nda0`. On the X870E
`nda0` is not the second NVMe. The suite only reads, but the disk name is fixed in the source, so it has not run on the machine.

## Decision

- The X870E's P10 exit **accepts `syscall` over the bound**: the cost is about 3 ns a system call in
  the slower of the two levels.
- **`p3` is exempt** from the X870E's P10 exit. It is not to be run there as it is written.
- Nothing else changes: `syscall` is still measured and reported, the bound stays 1.02, `cargo xtask
  perf` still fails on it, and `p3` stays a bhyve gate. Neither part carries to a later phase or
  another machine.

## Consequences

- A boot that takes the slower level costs every system call a few nanoseconds more than stock's, for
  a reason not yet found.
- The X870E has no measurement of what `p3` covers.
