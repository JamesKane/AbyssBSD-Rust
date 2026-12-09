# ADR-0034: v1.0 is closed on `dc057fd`

- Status: Accepted (the owner, 2026-12-08)
- Date: 2026-12-08

## Context

Phase 11's exit is the [success criteria](../VISION.md#success-criteria-for-day-1-v10). The exit
runs of P11.10 are on one kernel, `dc057fd` ([ROADMAP.md](../ROADMAP.md), "v1.0 exit evidence").
Two things in them fall short of the criteria and the measurement rules as written:

- The criteria name a physical ARM64 machine, for the boot and for the performance gates. The
  Orange Pi 6 Plus has been out of scope since 2026-12-06, and did not run this kernel.
- [PERFORMANCE.md](../PERFORMANCE.md) §3 asks for at least 10 runs a side. The X870E's suites
  ran 3 (boot: 10). Its closest gate, `kbuild`, is 1.018 against 1.02, and the confidence
  intervals of its two benchmarks reach 1.021 and 1.022.

## Decision

The owner closes Phase 11, and with it v1.0, on `dc057fd`, with both accepted for this exit. Where
[ADR-0032](0032-v1-scope-and-performance.md) asked for no exceptions, these are the exceptions.

## Consequences

- v1.0's evidence for ARM64 is QEMU. What was last measured on the board stands under its own
  date: kyua in P11.6 (2026-12-03), the performance gates in P9.
- This accepts nothing for a later release. The criteria and PERFORMANCE.md §3 are unchanged.
