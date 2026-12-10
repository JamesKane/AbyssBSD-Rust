# Kernel text dumps

Status: **design, accepted by the owner 2026-11-30** ([ADR-0030](adr/0030-kernel-text-dumps.md)).
Nothing here is built yet.

After a panic the kernel writes its message buffer to a disk partition, and FreeBSD's unmodified
`savecore(8)` collects it at a later boot. It is FreeBSD's *textdump*: a few text files in a tar
archive, not a memory image.

## 1. The owner's decisions (2026-11-30)

1. **A dump partition on the Orange Pi's Samsung disk:** agreed. 1 GiB, type `freebsd-swap`, GPT
   label `abyssdump`, in the 530 GiB of free space at the end; the other partitions (AbyssBSD's
   and VectraOS's) do not change. It is made at stage 6, for the board test.
2. **Messages from a clean reboot** are not covered by a dump (§9), and were the complaint that
   started this. The follow-up proposed there is agreed.

## 2. Why a disk

On the Orange Pi the log ring in RAM reads as zeros after a reset, of either PSCI kind
([HARDWARE.md §4](HARDWARE.md#4-board-profile-orange-pi-6-plus-cix-p1--sky1)). The ring stays:
it works in QEMU, and nothing here depends on it surviving. The firmware's variables would hold
little and mean calling firmware from a broken kernel. VectraOS's warm boot after a panic keeps
RAM, and does not yet work on this board with devices running (its D101 and D191).

## 3. What userland sees

FreeBSD 15.1's tools run unchanged. The kernel provides what they use:

| Piece | Behavior |
|---|---|
| `DIOCSKERNELDUMP` on a disk node | Sets or removes the dump device (`PRIV_SETDUMPER`). One device at a time. Asked for encryption or compression, it answers as a FreeBSD kernel built without them (`dumper_create`): `EOPNOTSUPP` and `EINVAL`; `dumpon` then asks again without compression. A network dump is configured through `/dev/netdump`, which does not exist. The sector size must be 512 (`textdump_dumpsys` requires it) |
| `DIOCGKERNELDUMP`, `kern.shutdown.dumpdevname` | What `dumpon -l` and the plain listing read |
| `debug.minidump` = 1 | FreeBSD's default. `dumpon`'s `check_size` refuses a device smaller than RAM unless it is 1 |
| `/dev/dumpdev` | The link `rc.d/dumpon` makes and `rc.d/savecore` follows (devfs makes symbolic links already) |

`rc.conf` names the device (`dumpdev="/dev/gpt/abyssdump"`). `AUTO` takes swap lines from
`fstab`, and there is no swap yet.

## 4. On disk

FreeBSD's layout exactly (`sys/ddb/db_textdump.c`, `sys/sys/kerneldump.h`), so that `savecore`
reads it:

- 512-byte blocks, aligned to the **end** of the partition. From the highest address down: the
  last header, the ustar stream with its blocks in reverse order, the first header. `savecore`
  looks at the partition's last sector and reads the stream backwards from there.
- `struct kerneldumpheader`, magic `FreeBSD Text Dump`, version 4, with its parity word.
- Files: `msgbuf.txt` (this boot's messages, the panic report and backtrace among them),
  `panic.txt`, `version.txt`.
- Nothing is written in the partition's first 64 KiB (`SIZEOF_METADATA`, `db_textdump.c` and
  `kern_shutdown.c`).
- The header's fields are readable with no lock in a panic: the host name is copied when the
  device is configured (and again when it is set), the version string is fixed, the time comes
  from the counter and the boot time's atomics, and the panic string is formatted into memory
  set aside at configure time.

`savecore` writes `textdump.tar.N` to `/var/crash` and marks the header cleared. All of that is
userland's work.

**Order of writes** differs from FreeBSD, which writes the last header first. The size is known
before anything is written here (the message buffer is bounded), so: (1) zero the last sector and
flush, so that an older dump cannot be read half overwritten; (2) write the first header and the
stream, flush; (3) write the last header, flush. A dump cut short is no dump.

## 5. The write path in a panic

### Why FreeBSD's does not carry over

`ndadump` submits through CAM with polling, on the normal queues. That works because once the
scheduler has stopped, FreeBSD's mutex operations return as if they had succeeded
(`kern_mutex.c`, the `SCHEDULER_STOPPED()` returns). Ours do not, and should not: an NVMe I/O
queue is a sleeping `Mutex<IoQueue>`, submission takes `&Sleepable` and maps each buffer through
the IOMMU, and the admin queue's poll sleeps. A stopped CPU may hold any of it, halfway through
an update.

### A queue of its own

The dump uses nothing the running kernel uses:

- At attach the NVMe driver asks for one queue pair more than it uses for I/O, and reserves it
  only if it is **granted beyond those**: the I/O queues are what they would have been, whether
  or not a dump device is ever set, so the performance gate is not touched. Without a spare,
  that disk cannot dump (`ENODEV`). What each reference machine's controller grants against its
  CPU count is not recorded yet; stage 3 records it. Taking an I/O queue on a controller with
  no spare would change the I/O path, and is not done unless a machine needs it and the change
  is measured.
- At `dumpon` time, in a thread that may sleep, the driver creates the extra pair (completion
  interrupts off) and allocates everything a dump needs: the rings, one coherent **bounce buffer**
  of 64 KiB, and its PRP list. Coherent memory is mapped through the IOMMU once, for its life
  (`DmaTag::coherent`), so a panic maps nothing, behind the Pi's SMMU too. `DmaCoherent`'s reads
  and writes take no lock; they only maintain caches.
- In the panic the driver copies into the bounce buffer, submits one command, and polls its own
  completion queue.
- The normal I/O path does not change.

The interface, in `sys/storage`:

```rust
/// A disk's way to be written in a panic. No method takes `&Sleepable`,
/// so none can take a sleeping lock.
pub trait DumpTarget: Send + Sync {
    /// Writes whole sectors from `data` (at most the bounce buffer).
    fn write(&self, lba: u64, data: &[u8]) -> Result<(), DumpError>;
    /// Makes what was written durable (the NVMe Flush command).
    fn flush(&self) -> Result<(), DumpError>;
}
```

`DiskQueues` gains `fn dump_target(&self, s: &Sleepable) -> Option<Box<dyn DumpTarget>>`.

### Rules

| Rule | How it is held |
|---|---|
| No sleeping | By type: no `&Sleepable` anywhere below the entry point. The type rules out sleeping locks only: the two rules below are held by review and tests |
| No allocation (a stopped CPU may hold the heap's lock) | All memory comes at `dumpon` time. In tests the allocator panics if called during a dump |
| No waiting for a lock | `try_lock` only. A lock that is held skips the dump |
| Every wait ends | A deadline per command and one for the whole dump, by the counter, with a spin bound if the clock is not up |
| A failure reboots anyway | Today a second panic halts for good, which on the Pi needs a power cycle. A panic, a fault or a timeout **during a dump** goes straight to the reset |
| Once | A flag set before the first register access |
| The watchdog | **Armed** before the dump, for its whole deadline and the reboot wait, so that a hard hang in it still resets the machine, and patted between commands; from the list under `try_lock`. Each watchdog's `arm` and `pat` must be checked for locks of their own (stage 4) |

### When it cannot work

The dump is skipped, with a line saying why, when: no device is configured; the controller has
failed, or reports fatal status, not ready, or all ones; a controller reset is under way; a lock
it needs is held. A panic **does not reset the controller** to rescue a dump. `Controller::reset`
deletes every queue, so `disable_queues` marks the dump queue gone, `restart` creates it again,
and only then is it marked usable.

It is also best effort when the panic is in the NVMe driver, the IOMMU code or the memory they
use.

### Where in the panic

In `panic` and `fatal_trap` alike: stop the other CPUs, print the report and backtrace, **dump**,
then everything `stop()` does today: QEMU's exit, the wait of `kern.panic_reboot_wait_time`, the
reset. A CPU that did not stop cannot touch the dump queue.

The messages are read from the ring's memory without `CONSOLE`'s lock. `console::msgbuf()` takes
that lock and allocates, so the panic path needs a read-only view in `lib/base/logring`, copied
out piece by piece into the bounce buffer. A CPU that did not stop may still be adding lines;
the text is best effort, as it is after a reset.

## 6. Panics while shutting down

The panic that was seen on the board came while devices were being detached.
`kern_reboot` syncs and unmounts file systems, then `devices::shutdown` detaches drivers in
dependency order, and the NVMe driver's `stop` withdraws its disks and disables the controller.
Any driver that panics after that could not dump, and nothing orders an unrelated driver (the
GPU's) before the disk.

So the **dump controller is shut down last**: `Manager::shutdown` moves it, with what it depends
on (its bridges, its IOMMU), to the end of the order. That keeps the order valid, since moving a
supplier and all it needs later breaks no edge from the others. Its disks are withdrawn then too;
until then the dumper stays configured. A panic inside that last step is not dumped.

## 7. Keeping a raw write safe

This path writes to a disk around the file systems, GEOM's access counts and the buffer cache. On
the Pi the same disk holds AbyssBSD's root and VectraOS's partitions.

- **One bounds check**, FreeBSD's `dump_check_bounds`: every write lies in the range captured when
  the device was configured, past its first 64 KiB, in whole sectors. It is one pure function, the
  only place a partition offset becomes a disk address.
- **A mounted disk is refused**, and a configured one cannot be mounted: the dumper holds the
  claim a mount takes (`Disk::claim_for_mount`, [VFS.md §11](VFS.md#11-mounting)). FreeBSD does
  not check this.
- **It holds nothing against opens.** `rc` runs `savecore` after `dumpon`, and `savecore` opens
  the configured device for writing to clear the header. So the dumper adds no read, write or
  exclusive count to the GEOM provider: the claim is not one (the mesh's counts come from opens,
  mounts and tables), as FreeBSD's `g_dev_setdumpdev` only records the dumper.
- **A partition that goes or changes takes its dumper with it.** FreeBSD removes the dumper when
  the provider is destroyed. Here it is removed when the disk or partition is withdrawn, and
  when it is resized, before the new table is published, with a line saying so.
- **Against a corrupted descriptor** (a panic may follow stray writes): the range, namespace and
  bus addresses carry a checksum taken at configure time and verified before the first command.
  It lowers the risk and cannot remove it. FreeBSD has no such check.

## 8. Tests

| Level | What it shows |
|---|---|
| Host, a pure crate for the format | Header and parity, ustar, reverse layout, the order of §4's writes against a recording target, the bounds function at every edge |
| `abi-check` | `struct kerneldumpheader`, `struct diocskerneldump_arg` |
| QEMU, two boots, NVMe behind the SMMU, both arches | FreeBSD's `dumpon` configures a partition; the kernel panics; in the second boot FreeBSD's `savecore` extracts a `msgbuf.txt` holding the panic line. Needs a case that boots FreeBSD's base twice with one NVMe disk (to be built; the pieces exist in the warm-reset and SMMU cases) |
| QEMU, faults | A panic with an I/O queue's lock held; a panic and a timeout inside the dump (it still reboots); a failed controller; allocation during the dump; a mount of the dump device and a dump on a mounted one (both refused); a panic during device shutdown |
| Orange Pi | **QEMU cannot prove the board**, as the log ring showed. Panic AbyssBSD, then from stock FreeBSD run `savecore -C /dev/nda1pN`, an independent reader on the real disk, which only checks; then collect it under AbyssBSD |

## 9. Not covered

- **Hangs.** If no code runs, nothing is written. A long wait on a spin lock already panics, and
  so is covered. A watchdog reset is not. (The SBSA watchdog's first stage raises an interrupt
  that could panic; that is a separate piece of work.)
- **Messages after `syslogd` stops in a clean reboot.** No panic, no dump. **Agreed follow-up:**
  a tunable, off by default and an extension FreeBSD does not have, that writes the same textdump
  during an ordinary reboot; `savecore` would then collect it like any other. By the time of
  the reset the disk is gone (§6 only makes it last), so it would be written after the file
  systems are unmounted and **before** the devices are detached, with the system still running.
  What is printed while they detach would still be missed, unless it panics (§6).
- A memory dump for a debugger, compression, encryption, network dumps, more than one device.
- Panics before `rc.d/dumpon` has run, as on FreeBSD without an early dump device.
- Disks other than NVMe. AHCI (the Z690-A) and virtio-blk can add a `DumpTarget` later.

## 10. Stages

Each ends with its tests passing on both architectures.

1. The format crate and its host tests.
2. `DumpTarget`, the ioctls and sysctls, and the guards of §7.
3. The NVMe dump queue, with its reset handling.
4. The panic path: placement, the failure rules, the lock-free ring read, the watchdog, and the
   shutdown order of §6.
5. The QEMU two-boot and fault cases. With this stage: textdump-only and the single device go in
   [compat-deviations.md](compat-deviations.md), and [MULTIUSER.md](MULTIUSER.md)'s line saying
   `dumpon` and `savecore` find no dump device changes.
6. The Orange Pi: the partition (§1), then the board test.

### Status, 2026-12-10

Stages 1 to 5 are built and tested on both architectures. Boot cases: `*-panic-reset` (a panic
writes the dump, the second boot reads it back), `*-dump-lock`, `*-dump-panic`, `*-dump-timeout`,
`*-dump-failed` and `*-dump-alloc` (each fault ends in a reboot with no dump on the disk; the
test kernel's allocator panics on an allocation in the dump), and `x86_64-dump-savecore`, where on
a FreeBSD host the real `savecore` extracts the guest's dump. The multiuser case runs FreeBSD's
`dumpon`. The order of §6 is tested on the dependency graph only (a panic in the middle of device
shutdown has no boot case). `abi-check` covers both structures. Stage 6 is done (2026-12-10): on the Orange Pi 6 Plus a 1 GiB `abyssdump` partition (`nda1p9`,
freebsd-swap, in the Samsung's free space) took a dump from `sysctl debug.kdb.panic=1`, and stock
FreeBSD's `savecore` read it back (`Dump Status: good`, 25,088 bytes: msgbuf.txt, panic.txt,
version.txt). Two bugs showed only on the board. The whole-dump deadline was taken from the
kernel's time since boot but compared with the raw platform counter, which on hardware counts from
power-on, so the dump was late before its first write (QEMU's counter starts at zero, so no case
saw it). And a failed write said only `Sink`; the panic report now names the operation, the
controller's status and the sector.
