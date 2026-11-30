# ADR-0032: v1.0's scope, and full performance compliance at its exit

- Status: Accepted (the owner, 2026-11-30)
- Date: 2026-11-30

## Context

ROADMAP's Phase 11 list differed from VISION's v1.0 criteria: it had work no criterion needs and
lacked work they depend on ([PHASE11.md](../PHASE11.md)). Phase 10 closed with performance
exceptions ([ADR-0028](0028-x870e-p10-exit-syscall-and-p3.md)), which were for its exit only.

## Decision

**In v1.0:** self-hosting; swap, page queues, and the out-of-memory kill; UFS2 SU+J and the
unclean-boot path; speculation mitigations to FreeBSD's defaults; the `unsafe` review and the
known-bug list; the triage of every kyua failure; the performance gates; and an installation
guide, a supported-hardware list, and a current compat-deviations.

**After v1.0:** CPU idle states (`_CST`, `_LPI`, the broadcast timer); x86 IOMMU and interrupt
remapping; SMMUv2; Intel HWP; SCMI clients over PCC; suspend and resume, runtime power
management, and hotplug; the installed manuals.

**Only if needed:** scheduler tuning and lock-contention work, where a gate fails. Loader stack
canaries and arm64 PAC and BTI are left out, and recorded, if stable Rust cannot provide them.

**Not part of Phase 11:** kernel text dumps ([ADR-0030](0030-kernel-text-dumps.md)). The session
that designed them may build them in its own work.

**Performance:** v1.0 exits only in **full compliance**: every component within 1.02 of FreeBSD
([ADR-0014](0014-performance-parity-per-component.md)), in bhyve, on the X870E, and on the Orange
Pi. No exception is granted in advance, and ADR-0028's do not carry: X870E `syscall` must pass,
and `p3` must be made safe to run there and pass. The Phase 10 exceptions were made so that its
gate would not wait on what this one requires.

## Consequences

- Phase 11 does not close with a component over the bound.
- The kyua criterion's "supported subsystems" still has to be defined (PHASE11.md, P11.6).
- `p3` needs work before it can run on a machine with other systems' disks.
- Design documents that put the deferred work in "P11" are to be retagged.
