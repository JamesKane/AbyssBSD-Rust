# ADR-0033: Release 2's scope

- Status: Accepted (the owner, 2026-12-08)
- Date: 2026-12-08

## Context

[ADR-0032](0032-v1-scope-and-performance.md) set what v1.0 contains. What came after was a list of
milestones with no release to hold them: RV64 (Phase 12), M-U, M-G, M-D, M-Z, and the work moved
out of Phase 11. M-D is Scoria ([ADR-0026](0026-desktop-scoria.md)), a desktop written in this
workspace, which is a large program of its own.

## Decision

Release 2 is:

- **M-G**, graphics;
- **M-Z**, OpenZFS;
- **an off-the-shelf desktop**, installed from FreeBSD's packages and set up with configuration
  files to approximate M-D;
- **sound**, [AUDIO.md](../AUDIO.md)'s stages A0 to A6;
- **an installer**;
- **RV64** (Phase 12);
- **eight behaviors brought to FreeBSD's**: jail addresses, `nice`, the four unenforced resource
  limits, swapping of shared memory, swap reservation with `vm.overcommit`, swap use in the
  out-of-memory kill, kernel dumps ([ADR-0030](0030-kernel-text-dumps.md)), and
  hardware breakpoints and watchpoints;
- **readiness for FreeBSD 16's packaged base system** (`pkgbase`): our kernel and loader as
  packages that a base upgrade does not replace, and installs and images made from packages;
- **three more machines**: the Radxa Dragon Q8B, the Mac Pro (Late 2013, parked until then), and
  a Dell OptiPlex 3060 Micro;
- **some of the features missing today**. Which ones is not yet decided; RELEASE2.md §10 proposes
  `pf` with NAT, `vlan`, `lagg`, `gif`, `wg`, bridge spanning tree, GELI and FUSE.

The desktop is Sway with `ly` for login. CPU idle states and a battery driver are not in Release 2.
The three machines are best effort. FreeBSD 15.x and 16.0 are both installed and upgraded, and the
gates are on whichever is released when the installer's work starts.

[RELEASE2.md](../RELEASE2.md) is its plan.

## Consequences

- Scoria (M-D) is a separate scope, not part of Release 2. ADR-0026 stands: it is still the desktop
  this project means to write.
- [INSTALLER.md](../INSTALLER.md) designs the installer and greeter as Scoria components, so
  Release 2's installer is not that design: it is our own, in text (RELEASE2.md §5).
- RV64 moves from "Day 2", before the other milestones, to one part of Release 2 beside them.
- M-U (userland) is not in Release 2.
- Sound's A5 needs isochronous USB transfers, which the USB track left out; they come with it.
