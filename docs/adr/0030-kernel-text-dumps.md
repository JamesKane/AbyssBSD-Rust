# ADR-0030: Panics are kept as FreeBSD text dumps on a disk, written by a path of their own

- Status: Accepted (the owner, 2026-11-30)
- Date: 2026-11-30

## Context

A panic's report must outlive the reset on machines without a serial port. The log ring in RAM
does that in QEMU. On the Orange Pi 6 Plus the memory reads as zeros after a reset
([HARDWARE.md §4](../HARDWARE.md#4-board-profile-orange-pi-6-plus-cix-p1--sky1)). FreeBSD writes
dumps to a disk, and its `dumpon(8)` and `savecore(8)` are part of the userland we run.

## Decision

The kernel writes FreeBSD's textdump format to a dump partition, through FreeBSD's interfaces, so
those tools work unchanged. It writes no memory dump. The write path is not the normal one: the
NVMe driver keeps a polled queue pair and its memory for dumps alone, and the interface takes no
sleep token, so that code in it cannot take a sleeping lock. [DUMP.md](../DUMP.md) is the design.

## Consequences

- A second way to write a disk, around the file systems and GEOM's checks, with guards of its own.
- A dump needs a queue the NVMe controller grants beyond the I/O queues; without one that disk
  cannot dump. The I/O path does not change.
- Textdump only, one dump device: deviations from FreeBSD, to be listed when built.
- Hangs, and messages late in a clean reboot, are not covered.
- Each further disk driver (AHCI, virtio-blk) implements `DumpTarget` to have dumps.
