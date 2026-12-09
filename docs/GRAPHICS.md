# Graphics

- Status: **Draft**. A forward design for M-G. Decisions here become an ADR at the start of M-G,
  together with ROADMAP open decisions 6 (graphics ABI) and 7 (drivers ported from Linux)
- Date: 2026-10-27
- Scope: the kernel side of graphics and display: buffer memory, synchronization, job submission,
  modesetting, and the user interface to them. Video codecs, NPUs, and audio are out of scope (§13)
- Inputs: [DRIVER-MODEL.md](DRIVER-MODEL.md) (§5.3, §8.4–§8.6, §9, §13.3, §17 question 6), the
  clean-room specifications in `~/Projects/OS/chinese-wall/specs/` (`panthor`, `linlon-dpu`,
  `sky1-dp-tx`, `adreno-a690`, `qcom-mdss-dpu`), and FreeBSD with `drm-kmod` as userland sees it

The short version: **the DRM user interface as FreeBSD's ports see it, implemented natively in Rust,
with no LinuxKPI.** Userland (libdrm, Mesa, Wayland compositors, Xorg) runs unmodified from FreeBSD
packages. Inside, buffers are VM objects with a device pager, device address spaces are owned by
the DMA layer, fences are a small crate whose signalling paths cannot block on memory, and display
hardware is an aggregate of drivers behind a KMS class.

## 1. Goals and non-goals

### 1.1 Goals

| # | Goal | Why |
|---|---|---|
| G1 | **FreeBSD's graphics userland runs unmodified**: `pkg install mesa-dri mesa-libs libdrm wayland sway` works as on FreeBSD with `drm-kmod` | The ABI target is FreeBSD userland ([ADR-0004](adr/0004-abi-target.md)). Vulkan and GL drivers are far beyond what we can write; Mesa already has panvk, Turnip, RADV, and Venus |
| G2 | **Drivers are safe Rust** and follow the driver model: framework-owned lifecycle, gates, grants | [DRIVER-MODEL.md](DRIVER-MODEL.md) G2, G4 |
| G3 | **No fence deadlock by construction**: the paths that signal fences cannot wait on memory reclaim | The defining bug class of GPU drivers (panthor 08 §8.4.2) |
| G4 | **A device can go away**: unbind, reset, or hang recovery never leaves userland holding memory the device can still reach, and never crashes the kernel | DRIVER-MODEL.md G2, G7 |
| G5 | **Performance parity** with FreeBSD and `drm-kmod` on the same machine, where FreeBSD has the driver | [ADR-0011](adr/0011-performance-parity.md), [ADR-0014](adr/0014-performance-parity-per-component.md) |
| G6 | **Both ISAs from the first driver**: nothing assumes x86 PAT, snooping, or a discrete GPU | Sky1 and the Q8B are non-coherent integrated GPUs; the X870E's are discrete and integrated |

### 1.2 Non-goals

- **LinuxKPI and `drm-kmod`.** Open decision 7 leans against them. This design assumes that, and
  needs only the user interface `drm-kmod` defines, not its internals.
- **Linux interfaces outside DRM**: sysfs, udev, uevents, fdinfo, debugfs. Where Mesa or a
  compositor needs what they give on Linux, we provide FreeBSD's equivalent (sysctl, devd).
- **fbdev** (`/dev/fb*`) for userland. The kernel console keeps its own path (§7.6).
- **New userland graphics APIs.** M-D's compositor (Scoria's `scoriad`, on libdrm, GBM, and
  Vulkan) uses the same interfaces as everything else.

## 2. The ABI decision

**Proposal: DRM-compatible, as FreeBSD userland sees it.**

- Userland reaches GPUs through `/dev/dri/card<N>` (primary, modesetting) and
  `/dev/dri/renderD<128+N>` (render-only) device nodes, with the DRM ioctls, `read()` for events,
  `mmap()` at offsets the driver hands out, and `poll`/kqueue.
- **Request numbers are FreeBSD's.** libdrm on FreeBSD is built with `<sys/ioccom.h>`, whose
  direction bits and 13-bit size field differ from Linux's `_IOC`. The dispatcher decodes
  FreeBSD's encoding. It never assumes Linux numbering.
- **Structure rules are DRM's.** A caller may pass a structure shorter or longer than the
  kernel's. Shorter is zero-extended; longer must have zero tail bytes (panthor 10 §10.1.2).
  Object arrays carry a stride (panthor 10 §10.1.3).
- **Driver identity is Linux's driver name** in `DRM_IOCTL_VERSION` (`panthor`, `msm`, `amdgpu`,
  `virtio_gpu`), because Mesa's loader selects its driver by it. These names go in
  `compat-deviations.md` only where FreeBSD's `drm-kmod` would report something else.
- **Discovery is FreeBSD's.** How libdrm on FreeBSD finds devices and bus information (devfs names,
  `hw.dri.*` and `dev.drm.*` sysctls) is **to record** from FreeBSD 15.1 with `drm-kmod` on the
  build server, and reproduced byte for byte, as `devinfo` is.

**Why not a new interface.** It would mean new Vulkan and GL drivers, or a translation layer in
userland, for every GPU. That is several person-decades of Mesa. M-D's compositor runs on libdrm,
GBM, and Mesa's Vulkan drivers from ports ([DESKTOP.md](DESKTOP.md) §6) and gains nothing from a new kernel
interface that DRM/KMS lacks.

**Sources.** We may use DRM's user interface headers (`include/uapi/drm/*.h`, MIT), libdrm (MIT),
Mesa (MIT), and the clean-room specifications. Kernel sources are used only where the file is
under MIT or BSD terms, checked per file (amdgpu's are largely MIT; NVIDIA's open kernel modules
are dual MIT/GPL). GPL-only DRM core and driver files are never read
([ADR-0007](adr/0007-license-and-clean-implementation.md)).

## 3. Overview

```
 userland    Mesa (panvk, Turnip, RADV, Venus)   libdrm   compositor / Xorg   kmscube   igt
──────────────────────┬──────────────────────────────────────────┬───────────────────────────────
 files                │ /dev/dri/cardN  /dev/dri/renderD128+N    │ dma-buf fds, sync-file fds
                      │ (DRM file: handle tables, events, master)│ (file types: SCM_RIGHTS, kqueue)
──────────────────────┴──────────────────────────────────────────┴───────────────────────────────
 sys/drm      ioctl dispatch · GEM handles · PRIME · syncobj · KMS atomic core · vblank · leases
              render class (RenderDevice)             │ kms class (KmsDevice; CrtcHw, PlaneHw, …)
──────────────────────────────────────────────────────┴──────────────────────────────────────────
 (in sys/drm) Fence (syncobj.rs) · timeline syncobj · Reservation (resv.rs) · SyncFile · sw_sync; no separate crate
 sys/vm       BufferObject (VM object + device pager) · DmaBuf · reclaim hooks
 sys/vm::dma  IoAddressSpace · IoPageTable<F> · BusAddr · ReservedRegion       (+ sys/iommu, after v1.0)
──────────────────────────────────────────────────────────────────────────────────────────────────
 drivers      gop-kms   virtio-gpu   panthor   linlondp + sky1-dp + phy + panel   amdgpu   msm …
──────────────────────────────────────────────────────────────────────────────────────────────────
 libs         drivers/gpu/common/edid · DP AUX and link training (drivers/gpu/cix/sky1-dp-tx, not yet a shared lib) · drivers/gpu/common/drm-fourcc · drivers/gpu/common/kms-check (host-tested)
```

| Crate | Contents | `unsafe` |
|---|---|---|
| `sys/drm` | DRM files and ioctls, GEM handle tables, PRIME, syncobj, the KMS object model and atomic core, vblank, master and leases, the render and KMS class traits | none beyond the char class |
| (was `sys/fence`) | Fences, timeline objects, reservations, sync files live in `sys/drm` (`syncobj.rs`, `resv.rs`, `sync_file.rs`, `sw_sync.rs`); a separate crate was not needed | none |
| `sys/vm` (extended) | `BufferObject`, the device pager, `DmaBuf`, reclaim integration | yes (it is the VM) |
| `sys/vm::dma` (extended) | `IoAddressSpace`, `IoPageTable<F>`, `BusAddr` | yes |
| `drivers/gpu/common/edid`, `drivers/gpu/common/drm-fourcc`, `drivers/gpu/common/kms-check` | Pure logic: EDID and DisplayID, DP link training state machines, pixel formats and modifiers, atomic-state validation | forbidden |
| `drivers/gpu/` | GPU and display drivers | **forbidden** |

## 4. Memory

### 4.1 Buffer objects

A **`BufferObject`** is a VM object (FreeBSD's `vm_object_t` role) with a device pager. It is the
single type behind GEM handles, dma-bufs, scanout buffers, and GPU allocations.

| Backing | Used for | Pages |
|---|---|---|
| `System` | Most buffers on integrated GPUs (Sky1, Q8B, Radeon iGPU) | Ordinary pages, allocated at first fault or first pin, swappable while unpinned |
| `Contiguous` | Scanout without an IOMMU, firmware buffers | From a `ReservedRegion` or a contiguous allocator |
| `DeviceLocal` | VRAM on discrete GPUs | A range of a BAR, managed by the driver's allocator; evicted to `System` |
| `Imported` | A dma-buf from another device | The exporter's object, attached (§4.4) |

- **Unified and discrete memory.** The same buffer type serves both kinds of machine. On a
  system on a chip whose display and graphics engines share the processor's memory (Sky1, the Q8B,
  the Radeon iGPU), a buffer is `System` pages and moving it between devices is a matter of mapping
  the same pages, not copying. On a discrete card it may be `DeviceLocal`, and sharing it makes it
  `System`. Two more properties are chosen **per buffer by the driver**, not assumed from the
  architecture: the **cache mode** of its CPU mappings (write-back, write-combined, uncached) and
  whether devices see the processor's writes without cache maintenance (**coherent**). The Sky1 and
  Q8B display and graphics engines do not snoop, so their buffers are `System` and not coherent:
  the core calls the driver's `sync_for_device` before a commit shows one, and `sync_for_cpu`
  before the processor reads what a device wrote. A snooping device (any x86 machine's) is
  coherent and costs nothing. `Placement` (backing, cache mode, coherent) is data the driver gives
  when a buffer is made; only cached `System` pages are built so far, and the others refuse with
  `EOPNOTSUPP` until the virtual memory support they need exists.
- **Lifetime.** A buffer is counted, held by GEM handles, dma-buf files, CPU mappings, device
  mappings, and in-flight jobs. It is **not** binding memory: it may outlive the driver that made
  it (DRIVER-MODEL.md §4.1). After the binding goes, its device mappings are gone (§4.3) and CPU
  faults on `DeviceLocal` pages deliver `SIGBUS`, as FreeBSD does for a destroyed device's pager.
- **Pinning.** A buffer the device is using right now (scanout, an active job) is pinned. Unpinned
  buffers may be evicted. Pin counts belong to the binding's ledger.
- **Labels and accounting.** Per-file and per-device totals are exported through sysctl
  (`kern.abyss.drm.*`), in place of fdinfo.

### 4.2 CPU mappings

- `mmap` on a DRM file at an offset the driver returned (`*_MMAP_OFFSET`) resolves, through the
  file's offset table, to the buffer. This is FreeBSD's `d_mmap_single` returning a VM object, and
  [DRIVER-MODEL.md §9.1](DRIVER-MODEL.md#91-classes)'s `CdevOps::mmap` should be specified the
  same way when the char class is built.
- Each mapping has a **cache attribute** chosen by the driver per buffer: write-back, write-combined,
  or uncached. It is fixed while the buffer has any CPU mapping.
- **Population is at fault time**, under the object lock, never under a fence wait.
- **Revocation.** `BufferObject::revoke_cpu_mappings()` tears down every user mapping, for eviction,
  for a moving `DeviceLocal` buffer, and for power transitions. The next access faults it back in.
- **Explicit cache maintenance** for non-coherent devices: `sync_for_cpu(range)` and
  `sync_for_device(range)`, behind the driver's `BO_SYNC` and dma-buf's `DMA_BUF_IOCTL_SYNC`.
- **User-mapped device pages.** A read-only page of a granted register window (panthor's
  `LATEST_FLUSH_ID`) is a `UserMmioPage` grant served by the same pager. It is swapped for a page of
  RAM holding a fixed value while the device is powered down, and its mappings are revoked on every
  power transition.

### 4.3 Device address spaces

GPUs translate through their own page tables, or through a system IOMMU context the driver
switches. Both are owned by the DMA layer, not the driver.

```rust
/// An address space a device translates through: a GPU VM, an SMMU context bank, a firmware window.
pub struct IoAddressSpace<F: PteFormat> { /* tables, IOVA allocator, ASID */ }

/// A page-table format: levels, granule, block sizes, and how one entry encodes an address.
pub trait PteFormat {
    const LEVELS: u8;
    const GRANULE: PageSize;
    fn encode(addr: BusAddr, attrs: PteAttrs) -> u64;   // safe: BusAddr is opaque
}

impl<F: PteFormat> IoAddressSpace<F> {
    pub fn map(&self, va: IoVa, bo: &BufferObject, range: PageRange, prot: Prot) -> Result<(), DmaError>;
    pub fn unmap(&self, va: IoVa, len: ByteCount) -> Unmapped;      // the TLB flush is a fence-able token
    pub fn root(&self) -> DeviceTableRef;                           // opaque; written into a register or ring
}
```

- **`BusAddr`** is opaque. It comes only from a mapping, and can be written only into a `PteFormat`
  entry or a register field typed as an address. Drivers still never see a physical address
  (DRIVER-MODEL.md §8). A user-visible device address (the NPU returns one) requires an IOMMU
  behind the device.
- **Formats** are data the driver supplies: Mali's AArch64-style tables (panthor 04), Adreno
  through per-process SMMU TTBR switching (`CP_SMMU_TABLE_UPDATE`, adreno-a690 03 §4), AMD's GPUVM.
  The SMMUv3 stage-1 backend uses the same AArch64 format, so it is one implementation.
- **`VM_BIND`.** Binding and unbinding are asynchronous operations with in-fences and out-fences
  (panthor 10 §10.4.3, msm). Page-table memory for a bind is allocated **before** the operation
  enters the fence-signalling path (§5.3).
- **Fixed windows and holes** (the NPU's 4 GiB windows less their top GiB, the Q8B VPU's TZ-reserved
  low 600 MiB, the GMU's fixed IOVAs) are constraints on the address space's IOVA allocator.

### 4.4 Sharing: dma-buf

- A **dma-buf** is a file (`DTYPE_DMABUF`, an AbyssBSD addition; FreeBSD's `drm-kmod` implements it
  inside LinuxKPI), so it passes over `SCM_RIGHTS`, can be `mmap`ed, and works with kqueue.
- **PRIME** (`PRIME_HANDLE_TO_FD`, `PRIME_FD_TO_HANDLE`) exports a GEM handle as a dma-buf and
  imports one as a handle. Importing a buffer the file already has returns the same handle.
- **Attachments.** Each importing device attaches, and gets its own device mapping of the
  exporter's buffer. The exporter decides placement: a `DeviceLocal` buffer shared with another
  device migrates to `System` and is pinned while attached.
- **Coherency between devices.** The producer's fence is the hand-off point. If the consumer does
  not snoop (Sky1's and the Q8B's display controllers), the producer's completion includes the
  cache clean. This is a property of the attachment, not a driver decision.
- **Implicit sync.** Each buffer has a reservation (§5.2). Userland that does not use explicit
  sync gets correct ordering from it, as on Linux and FreeBSD.

### 4.5 Reclaim

- Evictable buffers register with the VM's pageout as a **reclaim source**: under pressure,
  idle unpinned buffers are evicted (VRAM) or their pages swapped out (`System`).
- Reclaim **may wait on fences**. So nothing that signals a fence may wait on reclaim. §5.3 makes
  that a type rule.

## 5. Synchronization

### 5.1 Objects

| Object | What it is | User-visible as |
|---|---|---|
| `Fence` | One-shot completion with an error, a timeline, and a sequence number. Callbacks run in the signaller's context | Inside syncobjs, sync files, and reservations |
| `Timeline` | Ordered sequence of fences from one ring, group, or context | — |
| `SyncObj` | A container for one fence (binary) or a timeline of points | A per-file handle: the DRM syncobj ioctls, including `TIMELINE_WAIT`, `TRANSFER`, `QUERY` |
| `SyncFile` | A file holding one fence (possibly merged) | An fd: `poll`/kqueue `EVFILT_READ` signal on completion, `SYNC_IOC_MERGE`, `SYNC_IOC_FILE_INFO` |
| `Reservation` | Per-buffer list of fences by usage (kernel, write, read, bookkeeping) | Implicit sync; `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` and `IMPORT_SYNC_FILE` |

- Waits take absolute `CLOCK_MONOTONIC` deadlines, as the DRM ioctls do.
- **Deadline hints** from a waiter (a compositor waiting for the next vblank) propagate to the
  fence's driver, which may raise its frequency (`PerfDomain`, DRIVER-MODEL.md §9.3).
- A syncobj can be waited on through an eventfd (FreeBSD has eventfd), for compositors' event loops.

### 5.2 Locking several buffers

A submission locks the reservations of every buffer it uses. That needs a **wound-wait mutex**
with an acquire context: when two submitters lock overlapping sets in different orders, the
younger backs off, drops what it holds, and retries. `sys/sched` gains a `WwMutex` with an
`AcquireCx`, checked by the witness. FreeBSD has no counterpart outside LinuxKPI.

### 5.3 The signalling rule, as a type

Between the point a fence is published (another thread can wait on it) and the point it signals,
the code must not:

- allocate memory with a call that may sleep for reclaim;
- take a lock that is ever held while allocating that way;
- wait on another fence that could depend on this one.

In Linux this is a lockdep annotation. Here it is a context token: **`FenceSignalCx`**, created when
a job is armed and consumed when its fence signals. It cannot produce `Sleepable`, and the
allocator's sleeping entry points require `Sleepable`. Allocation on this path uses pre-reserved
pools (`KBox::try_new_in(pool)`). The scheduler's run, timeout, and completion paths take
`FenceSignalCx`. The witness additionally treats "held in fence-signalling context" as a lock class,
so a lock taken both there and around a sleeping allocation is a witness error.

## 6. Job submission

GPUs differ in who schedules: the kernel feeds rings (virtio-gpu, older AMD), or firmware
schedules groups the kernel binds to slots (panthor's CSF, Adreno's ringbuffers with GMU
assistance, AMD's MES, NVIDIA's GSP). `sys/drm` provides the common part once:

- **An entity per queue** (a panthor group queue, a ring), with priority from the DRM rules
  (`PANTHOR_GROUP_PRIORITY_*`, `capable` checks mapped to FreeBSD privileges).
- **Dependency resolution.** A job is held until its in-fences signal. Waiting is a fence
  callback, not a sleeping thread.
- **Run.** When ready, the job is handed to the driver's `RenderDevice::run(job, &mut
  FenceSignalCx) -> Fence`. For firmware schedulers, `run` writes to the ring and rings the doorbell.
- **Timeouts.** Each job has a deadline (panthor's default is in 07 §7.11). A timeout calls the
  driver's `timed_out`, which recovers in place (reset the engine, reload firmware, re-bind slots,
  DRIVER-MODEL.md §13.3) and reports which context was guilty. Guilty contexts are banned and
  their later submissions fail with `ECANCELED`, as on Linux.
- **No thread hop on the submit path.** Submission runs in the ioctl's thread up to the doorbell,
  unless a dependency is pending. Completion runs in the interrupt's filter or ithread
  (DRIVER-MODEL.md §6.5).
- Render drivers are `Concurrency::Concurrent`. Under `Serialized`, every ioctl would serialize
  with the interrupt threads.

## 7. Display (KMS)

### 7.1 Object model

The atomic KMS model: **CRTCs**, **planes** (primary, overlay, cursor), **encoders**,
**connectors**, **bridges** and **panels**, each with typed properties. Userland sees DRM's object
IDs, property IDs, and blobs. Legacy (non-atomic) ioctls are implemented on top of atomic commits,
as on Linux.

### 7.2 Hardware traits and aggregates

Display hardware is usually several devices (DRIVER-MODEL.md §5.3): on Sky1, the DPU (`CIXH5010`),
the DP transmitter (`CIXH502F`), the USB-DP combo PHY, an eDP panel (`CIXH5040`), and a backlight
(`CIXH5041`). Each member is a driver that publishes a narrow trait:

| Trait | Implemented by | Main operations |
|---|---|---|
| `CrtcHw` | DPU pipelines | `check(&CrtcState)`, `commit(&CrtcState, &mut CommitCx)`, vblank enable, scanout position |
| `PlaneHw` | DPU layers | formats and modifiers, `check`, `commit` |
| `EncoderHw` | DP-TX, HDMI, DSI | `mode_valid`, `enable(mode)`, `disable`, link training (with `lib/dp`) |
| `ConnectorHw` | DP-TX, panels | `detect`, EDID read, hot-plug interrupts, HPD-IRQ |
| `PanelHw`, `BacklightHw` | panel and backlight drivers | power sequencing, brightness |

A **synthetic aggregate node** (DRIVER-MODEL.md §5.5) attaches when its members have. It owns the
KMS publication, builds the object graph from firmware (`_DSD` graph endpoints, or the platform
description), and runs commits. A member that detaches takes the aggregate down first (graph
order), and the KMS device is revoked through its gate.

### 7.3 Atomic commits

- `check` is pure: `drivers/gpu/common/kms-check` validates the generic rules (plane-CRTC compatibility, format
  and modifier support, scaling limits, bandwidth when the driver gives a model) on the host. The
  driver's `check` adds hardware limits.
- Commits may be **nonblocking**. They wait on their buffers' fences (`IN_FENCE_FD`), program the
  hardware at the next vblank, and signal `OUT_FENCE_PTR` and page-flip events.
- **Events** (vblank, flip complete, `CRTC_SEQUENCE`) are read from the DRM file, as on Linux.
- **The commit sleeps.** The hardware is programmed on the committing thread under a sleeping lock
  (`drm commit`, level 240), so a controller or an encoder may ask firmware for clocks and resets:
  `EncoderHw::enable` and `disable` take the thread's `Sleepable`, and `CrtcUpdate` carries it.
  No spin lock is held over either. The vertical blanking handler never takes the commit lock.

### 7.4 Connectors, hotplug, and EDID

- Hot-plug interrupts and DP HPD-IRQs are handled in the connector driver's thread handler. They
  produce a devd notification (the exact `system`/`subsystem`/`type` strings are **to record**
  from FreeBSD's `drm-kmod`) and the DRM hotplug event that compositors listen for.
- EDID and DisplayID are parsed by `drivers/gpu/common/edid`, which is host-tested and fuzzed. Monitor data is
  untrusted input.
- DP over USB-C needs the Type-C event provider and PHY lane leasing (DRIVER-MODEL.md §9.3).

### 7.5 Firmware handover

UEFI leaves a display running (GOP). The design keeps it lit:

1. Boot: the kernel console draws on the GOP framebuffer (`fb-console`, as today).
2. **`gop-kms`**, a minimal KMS driver over the GOP framebuffer (one CRTC, one plane, one
   connector, no modes but the current one), is the first KMS device. It gives compositors a
   `/dev/dri/card0` on any UEFI machine and in QEMU, like Linux's simpledrm.
3. When a native display driver attaches for the same output, it **adopts** the running state
   (attach input `FirmwareState::LeftRunning`: no reset, read the current mode and scanout
   address), and `gop-kms` detaches. On the Q8B the SMMU's boot identity mapping for the display,
   and on Sky1 the IORT reserved-memory region for the GOP splash, stay until the first native
   modeset (DRIVER-MODEL.md §8.4).
4. The console moves with it (§7.6).

### 7.6 Kernel console

FreeBSD's `vt` picks among framebuffer back ends by priority (`vt_allocate`/`vt_deallocate` in
`sys/dev/vt/vt_core.c`): `vt_efifb` at boot, then `vt_fb` when a DRM driver registers a
framebuffer. AbyssBSD's `sys/vt` does the same: a KMS device publishes a console framebuffer, `vt`
switches to it, and switches back to the GOP buffer if the device detaches. When a DRM master holds
the display, `vt` stops drawing (`KDSETMODE` `KD_GRAPHICS`) as on FreeBSD, and panics take the
display back.

### 7.7 Backlight

Backlights are FreeBSD's `backlight(9)` devices (`/dev/backlight/backlight<N>`,
`<sys/backlight.h>`), so `backlight(8)` works. The DRM connector also exposes them as a property.

## 8. Device files and policy

- **Primary nodes** (`card<N>`) allow modesetting by the **DRM master** only. The first opener
  becomes master. `SET_MASTER`/`DROP_MASTER` need the same privilege checks as FreeBSD's
  `drm-kmod` (to record). Leases (`MODE_CREATE_LEASE`) let a compositor give a VR headset or
  another client its own CRTCs.
- **Render nodes** (`renderD<128+N>`) never modeset and never authenticate. Any process with access
  may submit work.
- **Permissions** come from devfs (`devfs.rules`; the `video` group, as FreeBSD's ports expect).
- **Capsicum.** An open render node, dma-buf, and sync file work in capability mode, so a sandboxed
  client can render. That needs `cap_rights` for their ioctls.
- **Jails.** Device nodes are hidden from jails unless devfs rules expose them, as on FreeBSD.

## 9. Drivers and order

| Order | Driver | Hardware | Why here |
|---|---|---|---|
| 1 | `gop-kms` | Any UEFI machine, QEMU, bhyve | Exercises the DRM file, GEM, KMS core, events, and console handover with no GPU |
| 2 | `virtio-gpu` 2D, then 3D (Venus, virgl) | QEMU | The test vehicle for fences, syncobj, dma-buf, and submission. Venus needs host-visible blob memory |
| 3 | Sky1 display: `linlondp` + DP-TX + combo PHY + eDP panel + backlight | Orange Pi 6 Plus | Specifications exist; the Tier 1 arm64 board's only display path |
| 4 | `panthor` (Immortalis-G720) | Orange Pi 6 Plus | Specifications exist; the hardest test of firmware loading, device MMUs, and the scheduler |
| 5 | amd64 native: RDNA2 (Radeon 610M iGPU, Navi 22) | X870E, Z690-A | §13 question 1; the desktop's metal target (DESKTOP.md §13) |
| Tier 2 | `msm` (Adreno 690 + DPU1) | Radxa Dragon Q8B | Specifications exist; depends on the PEP providers and the SMMUv2 backend |

The ROADMAP's M-G entry names RDNA2 as the first native GPU. The X870E has no Intel GPU: its boot
GPU is an NVIDIA RTX 4070, and its CPU has an RDNA2 iGPU.

## 10. Prerequisites from earlier phases

| Need | Where |
|---|---|
| Firmware store (GPU firmware by GPU ID) | DRIVER-MODEL.md §8.6 (P8) |
| Clock, reset, power, and SCMI providers; the platform description | DRIVER-MODEL.md §5.5, §8.5, §9.3 (P8) |
| Runtime PM with driver-held `PowerRef` | DRIVER-MODEL.md §8.5 (after v1.0) |
| `PerfDomain` (GPU DVFS) and thermal capping | DRIVER-MODEL.md §9.3 (after v1.0) |
| IOMMU backends (SMMUv3, SMMUv2) and device address spaces | DRIVER-MODEL.md §8.4 (SMMUv2: after v1.0) |
| `SCM_RIGHTS`, kqueue, eventfd, shared memory | P6 |
| evdev (compositors read input from `/dev/input/event*`) | `sys/evdev` (USB track) |
| VM objects with pagers, swap | P5, P11 |

## 11. Testing

- **Host**: `drivers/gpu/common/edid` and `drivers/gpu/cix/sky1-dp-tx` (its link-training simulator) against captured EDIDs and DP traces (fuzzed); `drivers/gpu/common/kms-check`
  against recorded atomic states; fence, timeline, and wound-wait algorithms model-checked with the
  in-house loom-style checker.
- **Differential**: the DRM ioctl results from libdrm's test programs (`modetest`, `drmdevice`) and
  `kmscube` on AbyssBSD and on FreeBSD with `drm-kmod`, on the same VM or machine.
- **Conformance**: igt-gpu-tools (MIT) for the DRM core and KMS, Vulkan CTS and dEQP for Mesa
  drivers, run the way kyua is: per test case against FreeBSD's result, or Linux's where FreeBSD
  has no driver, with known failures listed.
- **Detach stress**: unbinding a GPU under load leaves no mapping the device can reach, and userland
  sees `ENODEV` and `SIGBUS`, never a kernel fault (G4).

## 12. Performance

Components (ADR-0014), each against FreeBSD with `drm-kmod` on the same machine:

- `drm.submit`: submission rate and latency of empty and small jobs (virtio-gpu, amdgpu);
- `drm.bo`: buffer create, map, fault, and free;
- `drm.prime`: export and import, and cross-device scanout of a rendered buffer;
- `drm.flip`: page-flip latency to the vblank, and compositor frame time under `sway`;
- `drm.fence`: wait latency for an already-signalled and a just-signalled fence;
- application benchmarks (`vkmark`, `glmark2`, including the jellyfish scene of the acceptance
  capture, §14) as diagnostics.

Where FreeBSD has no driver (panthor on Sky1, msm on the Q8B), there is no baseline, and
[PERFORMANCE.md](PERFORMANCE.md) has no rule for that case yet (§13 question 7). Until it does,
those results are recorded and do not gate.

## 13. Open questions

1. **The amd64 native GPU.** Decided in [ADR-0018](adr/0018-desktop-architecture.md), which
   [ADR-0026](adr/0026-desktop-scoria.md) keeps: RDNA2 (amdgpu sources largely MIT, FreeBSD has
   `drm-kmod` amdgpu for a baseline). The Z690-A has a Navi 22 card, and the X870E and B650E have
   RDNA2 iGPUs. The
   RTX 4070 (NVIDIA's open kernel modules are dual MIT/GPL, GSP firmware does most of the work,
   and FreeBSD's baseline is NVIDIA's own driver) comes later.

   **2026-11-24:** both X870E GPUs were brought up far enough to read them, and the owner has chosen to
   carry the **Radeon first, on the iGPU**, to completion (§16), matching the ADRs. The RTX 4070
   (`drivers/gpu/drmn`'s NVIDIA half, `drivers/gpu/nvidia/nvgpu`, the clean-room `nvidia-nova` specification) stays where it
   stopped: identified, its Video BIOS and firmware files read, and the firmware security microcode's FRTS
   command run once on request (§9 of HARDWARE.md); the GSP boot waits.
   On FreeBSD a native GPU driver is a child of the PCI function's `vgapci` (`drmn0` under `vgapci0`
   in the QEMU corpus); the native drivers attach the same way.

2. **FreeBSD's discovery and policy details** (§2, §7.4, §8): sysctl names, devd strings, master
   privileges, device node modes. Record them from FreeBSD 15.1 with `drm-kmod` before writing
   `sys/drm`.
3. **Video codecs and NPUs.** The Linlon VPU and Iris speak V4L2 memory-to-memory; FreeBSD has no
   V4L2 in the kernel. The Zhouyi NPU has its own character device. They share §4 and §5 but need
   their own user-interface decision. A separate media document.
4. **`DTYPE_DMABUF` and `DTYPE_SYNCFILE`** are AbyssBSD additions. Does any FreeBSD tool (`fstat`,
   `procstat -f`) need to show them a particular way?
5. **Display Stream Compression, MST, VRR, HDR, and color management.** Not needed for the first
   drivers; the property model leaves room.
6. **Scheduler priority and privilege.** Which FreeBSD privilege stands for Linux's
   `CAP_SYS_NICE` in high-priority GPU contexts.
7. **Parity without a FreeBSD baseline.** ADR-0014 assumes FreeBSD runs the component. For drivers
   FreeBSD lacks, either the component does not gate, or it gates against another FreeBSD
   measurement of the same work (software rendering, or the same Mesa workload on a GPU FreeBSD
   does drive). Decided with the M-G ADR.

## 14. Phasing within M-G

M-G is accepted on **stock Wayland and Sway**: FreeBSD 15.1 packages (`pkg install sway foot
fastfetch glmark2 grim`), unmodified, with no AbyssBSD patches or settings beyond the renderer
choice in `WLR_RENDERER`. Scoria's `scoriad` is M-D's acceptance, not M-G's (DESKTOP.md §15).

Each step that puts a display up exits with the same **acceptance capture**: a `grim` screenshot of
a Sway session, taken on the machine under test and kept with the run's results, showing two
windows in their Sway frames:

1. a `foot` terminal running `fastfetch`, which names the OS (as FreeBSD 15.1-RELEASE: the compatibility contract keeps `uname -s` and `os-release` FreeBSD, docs/compat-deviations.md), the CPU, and the GPU;
2. glmark2's 3D jellyfish scene (`glmark2-es2-wayland -b jellyfish:show-fps=true --run-forever`),
   with its frame rate on screen.

The run's log records glmark2's `GL_RENDERER` and Sway's renderer, so the capture says what drew
it. Frame rates are diagnostics (§12), not gates.

| Step | Work |
|---|---|
| **M-G.0** | This document finalized, the ADR for open decisions 6 and 7, and FreeBSD `drm-kmod` behavior recorded (§13 question 2) |
| **M-G.1** | `sys/drm` core (files, GEM, KMS atomic core, events), `gop-kms`, `vt` handover. Exit: the acceptance capture on `gop-kms` in QEMU and on both reference machines, with software rendering (Sway on `pixman`, jellyfish on llvmpipe) |
| **M-G.2** | fences (in `sys/drm`), syncobj, sync files, dma-buf, `BufferObject` and its pager, `virtio-gpu` 2D. Exit: igt's core tests pass in QEMU, and the acceptance capture on `virtio-gpu` 2D with software rendering |
| **M-G.3** | `virtio-gpu` 3D (Venus), with dma-buf import and export through DRM format modifiers. Exit: `vkcube` and Vulkan CTS subsets in QEMU, and the acceptance capture accelerated: Sway on wlroots' Vulkan renderer over Venus (`WLR_RENDERER=vulkan`, with explicit sync), jellyfish on Zink over Venus |
| **M-G.4** | Sky1 display aggregate. Exit: native modesetting on the Orange Pi 6 Plus, hotplug, backlight, and the acceptance capture on the Sky1 display with software rendering |
| **M-G.5** | `panthor`. Exit: panvk runs `vkcube` and the CTS subset on the Orange Pi 6 Plus, and the acceptance capture there accelerated: Sway on Vulkan over panvk, jellyfish on panfrost |
| **M-G.6** | amd64 native GPU (RDNA2). Exit: parity with FreeBSD `drm-kmod` on the X870E and the Z690-A, and the acceptance capture on each accelerated: Sway on Vulkan over RADV, jellyfish on radeonsi. The desktop running accelerated is M-D.4, which follows |

## 15. Sky1 display: state and what the board must answer

`drivers/gpu/arm/linlondp` (the Linlon-D6 display processor) is built and host tested against a simulated
device written from the same clean-room specification, so the tests show the driver agrees with the
specification and with itself, not that the silicon does. Built: register model, block discovery,
mode to timing registers (modes that overflow a field are refused, not truncated), one display's data
path with the two-phase stop, interrupt decode, and the card (one display controller per pipeline, one
plane per layer, linear buffers one to one, non-coherent dumb buffers). Not built: the kernel glue
(registration as an ACPI driver for `CIXH5010`, clocks, interrupt, memory mapping through the SMMU),
the firmware-adoption path, scalers, rotation, compressed buffers, colour management, write-back,
side-by-side composition, and every encoder (DP-TX, combo PHY, eDP panel, backlight).

From the board's ACPI dump (`tests/corpus/opi6p/freebsd/acpidump-dt.txt`): pipeline clocks are named
`pipeline@0` and `pipeline@1` in `CLKT`, the main clock `aclk` is pinned at 800 MHz
(`aclk_freq_fixed`), `enabled_by_gop` is 0, `_CCA` is 0 (not coherent), and power is an ACPI power
resource that the ACPI bus switches on before attach. The firmware leaves DPU 4 running 1920x1080
(DisplayPort 4), so adoption matters on this board.

Open questions for the board session (the specification leaves them open):

1. Whether a second config-valid write before the first latches is safe (03 §3.4); the card avoids it.
2. Whether the config-valid readback (1 until latched) holds on the D6 as the vendor notes say; the
   two-phase stop and the first enable poll it.
3. Where `BS_PROG_LINE` counts from, and whether the programmed-line interrupt falls after the latch
   (the card completes commits on it).
4. Whether the display takes the 5 DPU stream IDs with one translation (08 §8.2.1) and how a buffer's
   pages are mapped for it (the card asks the platform for a device address per buffer).
5. The driver name Mesa pairs with: `komeda` is the FreeBSD port's and the specification's; not yet
   checked against the Mesa in the 15.1 packages (the freedesktop host refuses automated fetches).
6. A buffer's pages must stay resident while mapped; the core has no pin yet.

### 15.1 DisplayPort transmitter (`drivers/gpu/cix/sky1-dp-tx`)

Built and host tested against a simulated core and sink (same caveat as above): register model, the
AUX channel (chunking, defer and timeout retries, I2C over AUX, EDID), sink capability parsing, rate,
lane and colour-depth selection, link training (clock recovery, equalisation with TPS2/3/4, rate
fallback, a clean end), the video stream registers, and bring-up and teardown of one SST link. The PHY
is a trait (`link::Phy`) for the combo-PHY (USB-C) and eDP-PHY drivers, which are not written.

Not built: the kernel glue (ACPI `CIXH502F`, clocks, reset, interrupt thread, HPD work), the `Phy`
implementations and Type-C lane muxing, the RCSU video adapter, `EncoderHw`/`ConnectorHw` over it,
firmware adoption, the eDP panel and backlight, multi-stream, audio, secondary data packets, panel
self refresh, variable refresh, HDCP, fast retraining, YCbCr output.

Questions for the board: whether the sync inversion (`Config::invert_sync`, specification 02 §2.6.1)
is right for a sink that honours the polarity bits; the DATA_CONTROL and TU_CONFIG field meanings;
whether the interrupt cause is clear on read; whether the PHY wants lane 0's drive for every lane; the
exact `CIXH502F` `_DSD`, `CLKT` and `RSTL` names (needs the DSDT; the corpus has them).

### 15.2 USB-C/DisplayPort combo PHY (`drivers/gpu/cix/sky1-usbdp-phy`)

Built and host tested (simulated registers and interface window): the initialisation tables for DP only,
USB plus DP in both orientations, and USB only; powering the shared core in the specified order with
orientation first and the clock retried; the controller-side interface (prepare, init, power-state
handshakes); the rate change (PLL1 bracket, per-rate values, lane selection by mode and orientation);
drive levels with the table's filler cells; and `sky1_dp_tx::link::Phy` over it.

Powering the core sleeps (clocks and resets go to firmware), so it has its own sleeping lock
(`sky1 phy power`, level 245). A link training's first rate change powers the core:
`link::Phy` passes the caller's context through (`Phy::Cx`, here the thread's `Sleepable`), so
`sky1-dp-tx` does not depend on the scheduler. The transfers to the sink that come before it work
with the core down. Powering the core just before them instead failed the first transfer of every
one of 21 enables on the Orange Pi 6 Plus.

The DisplayPort driver holds one sleeping lock (`sky1 dp channel`, level 242) over each use of the
sink: a commit bringing a link up or taking it down, the hot-plug thread and the first read of a
sink. The sideband (AUX) channel is one register set, so two users at once take each other's
replies. A connector query comes without a thread's token: it only tries the lock, and while another
holds it answers from the hot-plug line.

Not built: the USB 3 side's use of the same core (shared-user accounting), the Type-C controller that
supplies mode and orientation (`rts5453` exists for the PD side), the S5 orientation write and reset and
clock handles (a `Platform` trait stands for them), the eDP PHY of unit 2, and the firmware-handover byte.

Board questions: the 8.1 Gb/s `SS_CTRL3`/`SS_CTRL4` writes (taken as `0x0062` to control 3 and `0x0004`
to control 4; the vendor's text writes control 3 twice); whether PLL1's lock bit (`0xE001` bit 7) is
valid (recorded, not required); the PMA lane map encoding on a flipped cable in DP-only mode; whether
the orientation reaches the S5 bit after a hot plug under ACPI; whether lane 0's drive suits all lanes.
The board's boot display (DP 4) is PHY 3 in DP-only mode.

### 15.3 Kernel glue: state and what the firmware tables showed

Built: `linlondp::komeda`, the ACPI driver for `CIXH5010`, registered in the arm64 driver table. It pins
`aclk` from the firmware property, takes the pipeline clocks by their `CLKT` names, maps the registers
and interrupt, takes a DMA tag (non-coherent, 40 bits), discovers and initialises the blocks, and builds
the card. Scanout memory maps through the unit's translation domain, or as one contiguous run if the
stream bypasses translation (`Gem::frames`). A unit the firmware left scanning out is declined, so the
boot console stays (adoption is not built). The card is not registered until an output joins it. A
corpus test checks all five units' registers, clocks and resets against the board's firmware.

From the DSDT (`tests/corpus/opi6p/freebsd/acpidump-dt.txt`), for the next drivers:

- `CIXH502F` (DP 4): memory 0 `dp` `0x14224000`, 1 `dsc`, 2 `dp_phy` `0x1422FF00` (256 B), 3 `dp_rcsu`
  `0x14210000` (`0x304` B); clocks `vid_clk0`, `vid_clk1`, `apb_clk` (SCMI 57, 58, 63); reset
  `dp_reset` (index 28); `_DSD` `dp_phy` references `\_SB.UCP3.UDPP`, and graph ports 0 and 1 lead to
  `DPU4` `pipeline@0` and `pipeline@1`. The graph builder already makes `dp_phy` a required edge.
- `CIXH2033` (PHY 3): `_DSD` `id` 3, `default_conf` 2 (DP only), **`cix,usbphy_syscon` references
  `CRU0`** (the specification says ACPI has no syscon reference: it does), `phy-status` `"usb"`;
  clock `pclk` (119); resets `preset` (index 54) and `reset` (58); children `USBP` and `UDPP`.

Not built, in the order they are needed: a lease on the system controller's orientation register
(`sky1-syscon` has none yet); the PHY and DP-TX ACPI drivers and the hand-over of the PHY object between
them (a registry keyed by unit stands in until the M-G PHY provider is designed); the RCSU video
adapter; encoder and connector objects over the transmitter; the hot-plug interrupt thread; the
aggregate that registers the card when its output attaches; and adoption of the firmware's running
display, which the boot display (DP 4) needs before any of it can drive that connector.

### 15.4 The transmitter's driver and the chain to a card

Built (host tested; not run on hardware): `drivers/gpu/common/edid` (base block: detailed timings, name, size, depth;
malformed data is an error, not a panic); `drivers/gpu/cix/sky1-dp`, the ACPI driver for `CIXH502F`, with the
hot-plug interrupt thread, an encoder (link up, video clock, video adapter, stream on) and a connector
(detect, modes from the monitor or the standard fallback list, EDID), published by unit number; and the
display driver (`komeda`) now waits for the transmitter of its number, builds the card with that output
and registers it. A mode is offered to userland already adjusted for the core (back porch of 12 pixels
at least) and, as the vendor does, with its sync polarities inverted (`Config::invert_sync`), so the
display processor and the transmitter are given the same timing without a fix-up hook in the core.

Declined or waiting by design: a unit the firmware left running (display or link), so the boot display
(unit 4) keeps its console; unit 2 (eDP: its PHY and its panel `CIXH5040` have no driver; the driver
table's ledger test records the wait).

Not built, in order: adoption of the running display (what unit 4 needs); the hot-plug uevent to
compositors; retraining on a sink's attention pulse; the second pipeline's stream and YCbCr output;
bandwidth checks beyond the mode list's; the eDP PHY, panel and backlight; the Type-C controller feeding
the PHY's mode and orientation; then the board session, which answers the open questions in §15 to
§15.3 (two needing a sink: the sync inversion and the interrupt cause's clear-on-read).

### 15.5 Adoption of the firmware's display

Built (host tested against the simulators): a display unit or transmitter link that firmware left running
is taken over instead of declined.

- **Display processor.** A pipeline whose timing generator runs is marked running and not reset; its pixel
  clock is joined unchanged. The first mode set keeps the display (no stop, no clock change) if the mode
  asked for has exactly the timing the pipeline runs and a pixel clock within 1 % of firmware's; the
  layers it does not use are then hidden in the same latch. Any other mode takes it down by the ordinary
  two-phase stop and starts again. Later mode sets are ordinary.
- **Transmitter.** A running stream is adopted without a reset, PHY preparation or training; only the
  interrupt mask is written. The first encoder enable keeps the stream if the registers hold exactly what
  the mode would write (timing, polarities, colour depth), and otherwise resets the block and the PHY and
  trains afresh.
- **If nothing could be shown** (no layer's buffer could be mapped), the firmware's picture is left as it
  is rather than replaced by a blank one.

**The memory path.** Firmware's scanout streams bypass the SMMU (IORT reserved-memory nodes), so the unit
gets one translated context for all five of its streams, and the reserved range (`0x84800000`, 8 MiB) is
mapped to itself in that domain *before* any stream leaves bypass (docs/IOMMU.md §4.9): a display scanning
the firmware framebuffer keeps scanning, and buffers mapped for client use are scattered pages through the
domain, never on the reserved addresses. Built: `Domain::identity_map`; `Iommu::group_context`; the
SMMU's group context (one domain and ASID for many streams, released once); the broker's named-component
path; the reserved ranges a named component may remap (`SmmuNode::identity_for`). Tested on the host
against the SMMU model (two streams starting in bypass, five ending translated, the framebuffer reading as
itself on each, release) and on the corpus (each display unit gets the 8 MiB range, the other named
components none); the kernel's SMMU boot cases still pass. Not exercised by any test: the broker's
named-component branch itself (QEMU has no named component behind an SMMU); the board is its first run.

Also unconfirmed until the board: that the firmware's sync polarities and porches are the ones the offered
modes carry (a mismatch only costs a visible blank, by the fallback above), and that the pixel clock reads
back as the SCMI rate it was set to.

### 15.6 What the Orange Pi 6 Plus showed

Sway 1.12 runs stably on the display processor's card at 1920x1080, 60 Hz, on the HDMI output (unit 4) and
on a DisplayPort monitor at up to 3840x2160 (`Hbr2 x4`); the atomic test commit and the real commit both
succeed. The hardware facts the driver now follows, each learned on the board:

1. **Resets.** Firmware releases only the unit it uses for the boot display. The driver releases
   `rcsu_reset`, then `ip_reset`, before the first register access (sky1-soc 02 §2.2, §2.4); otherwise the
   interconnect's monitor reports a non-secure access error for each unit.
2. **`MAX_LINE_SIZE`.** Reading a block's own `MAX_LINE_SIZE` (offset 8 of the first block) is refused on
   this part. The walk uses the global line size for every block and never reads it.
3. **SMMU.** A bypassed stream is switched to a translated one with one 64-bit store of word 0 after the other
   words are written, with no invalid window (an invalid entry faults the display, `C_BAD_STE`).
4. **Shared register windows.** The USB-C PHY's control window (`UCRU`) lies inside the FCH reset controller's
   window, and the audio one (`ACRU`) is shared with three audio devices. Both are declared, as the S5 one is.
5. **One card.** The native driver retires the firmware framebuffer card (`drm::retire_firmware_cards`) once
   its connector sees a monitor, so only `card1` remains; the console keeps drawing on the framebuffer memory
   the display scans.
6. **Link shutdown.** The bring-up after a link shutdown re-initialises the host side with a reset first
   (sky1-dp-tx 02 §2.11.2); a flag set at shutdown makes the next enable do it. Without it a mode switch
   leaves the link dead.
7. **The channel's reply codes.** The sink answers an I2C-over-AUX read with the channel's own reply field
   DEFER (`AUX_REPLY_CODE` = 2) while the I2C field reads ACK. The native field applies first
   (sky1-dp-tx 01 §1.4.3), and a DEFER is retried (32 tries for an I2C request). Short I2C replies are continued.
8. **EDID.** A sink that NACKs the E-DDC segment pointer (address `0x30`) ends the read, and what was read
   stands (the base block carries the modes). A failed I2C-over-AUX transaction is closed with a bare address
   packet, as the standard's helpers do; a transaction left open stops the sink answering. A failed link
   bring-up (`Aux(Nack)` right after a shutdown) is retried after a pause, then once from a full re-initialisation.
9. **Buffer release.** A flip can take effect a frame after its event is sent, so a buffer is released once
   three newer commits have replaced it (`retire` in `drivers/gpu/arm/linlondp/src/card.rs`); earlier releases showed
   as `F_TRANSLATION` faults from the unit's stream. If the latch can be later than one frame, release should
   follow the interrupt that confirms the latch (not seen).
10. **Detach.** The transmitter's register windows are revocable (`Window` in `drivers/gpu/cix/sky1-dp/src/lib.rs`):
    the driver gives them back at stop whichever of encoder and display unit detaches first; later reads give
    0 and writes do nothing.
11. **Mode list.** `drivers/gpu/common/edid` reads CTA-861 extension blocks (`drivers/gpu/common/edid/src/cta.rs`): the video data block's
    standard video codes, looked up in a table of the progressive 480p to 2160p timings (each entry carries the
    rate it is meant to give and a test checks it to 0.1 %), and the detailed timings after the data blocks.
    A size at a rate already given is not added twice; only the base block's first timing is preferred; a
    malformed extension gives no modes. The 4K monitor's connector offers 15 modes (2160p at 60, 50, 30, 25, 24
    Hz; 1080p at 120, 60, 50, 30, 24 Hz; 720p60/50; 576p, 480p, 640x480).

Verified on hardware: EDID read on three monitors; the first mode firmware never ran (1680x1050, an older
Acer) is stable; the 4K monitor steps through 2160p60 (`Hbr2 x4`), 1080p60 (`Rbr x4`), 1080p120 (`Hbr x4`),
720p60 (`Rbr x2`) and back with every link bring-up taking and no `F_TRANSLATION` faults; a Sway restart takes
the link down and up again cleanly.

Open: the sync polarities (a monitor that locks regardless of polarity shows the same picture); DisplayID
extensions, YCbCr 4:2:0-only modes, interlaced modes and the audio blocks are not read; the connector's
readout does not say the link rate and lanes.

## 16. Radeon on the X870E (Raphael, then Navi 22)

Specification: `~/Projects/OS/chinese-wall/specs/amd-rdna2` (sections 01 to 12; every source MIT).
Code: `drivers/gpu/amd/amdgpu` (MIT, with AMD's notices), `drivers/gpu/drmn` (the AMD half; "drmn" is the AbyssBSD kernel's
display and render driver name), `drivers/gpu/amd/kms` (the display card), `vgapci`.

Status: the Radeon 610M (Raphael, 1002:164e) drives the display, takes modes from the monitor's EDID, runs
Mesa's `radeonsi` on a render node, and runs Sway with hardware rendering. The Navi 22 (Z690-A) is not started.

### 16.1 Hardware facts

- **Attach.** `vgapci` maps the register window (BAR5, `Bar5` in the code), the doorbell aperture (BAR2) and the
  video memory window (BAR0), and adds `drmn`, which reads VRAM size (512 MiB) and the security processor's
  ready bit and declines a device that answers all ones. Nothing is written at attach.
- **IP blocks** (the discovery table in the last 64 KiB of video memory, read through the index registers):
  GC 10.3.6, SDMA 5.2.6, DMU (display) 3.1.5, PSP/SMU 13.0.5, interrupt handler 5.2.1, host data path 5.2.0,
  bus interface 7.3.0; 30 blocks, identical to Fedora's.
- **Video memory is carved from system memory.** `DCN_VM_FB_OFFSET` is `0x1840`, so video memory is system
  physical `0x1840000000` (ACPI-reserved), GPU address `0xF400000000`. BAR0 is a write-combining window onto the
  first 256 MiB of it. The loader's GOP framebuffer is the first 8,294,400 bytes of it, which is the test for
  "this GOP picture is this device's": compare the loader's base with BAR0's.
- **What firmware owns at handover:** video memory from 0 to the end of the GOP surface (9 MiB used) and the
  top 2 MiB (`0x1fe00000` on; the discovery table and the platform display firmware's windows). Everything
  else is the driver's.
- **The firmware's display:** pipe 0 only (plane, blend, output processor, timing generator and encoder 0),
  1920x1080 in a 2200x1125 total, linear 32-bit ARGB, pitch 7,680 bytes, no compression, at the first byte of
  video memory; the plane's system aperture covers all of video memory, so a surface anywhere in it scans out
  with no page tables. The encoder is in DVI mode. The display microcontroller (DMCUB) runs the platform's
  firmware (`SCRATCH0` `0x42`).
- **Page tables are off at handover.** Both hubs' contexts read `ENABLE_CONTEXT` clear; the display, the
  security processor and the interrupt handler use the system aperture alone. The capture is
  `tests/corpus/x870e/abyssbsd/raphael-drmn1-memory.txt`.

**Video memory layout** (BAR0 offsets; the host test `layout` in `gcring.rs` checks that nothing overlaps):

| At | What |
|---|---|
| 0 | the firmware's surface (the console's) |
| 9 MiB to 128 MiB | scan-out surfaces (the card's two), mode-set scratch |
| 128 MiB | interrupt handler ring (64 KiB) and its write-back slot |
| 144 MiB | GART table (2 MiB, physical `0x1849000000`) |
| 160 / 161 MiB | the security processor's ring, command and fence buffers / its staging buffer |
| 161 to 165 MiB | display firmware image and windows (the staging buffer's space, used one after the other) |
| 170 MiB | graphics ring, report words, clear-state buffer |
| 171 MiB | kernel interface queue |
| 172, 173 MiB | test page tables |
| 174 MiB | DMA ring |
| 175 MiB | eight compute rings (128 KiB each) |
| 176 MiB | page-table pools |
| 192 MiB | per-file fence-packet pages (1 MiB a file) |
| 200 MiB | metrics table (`smu_metrics`) |
| `0x1e000000` | the security processor's trusted memory zone (10 MiB) |
| `0x1fe00000` | firmware's (top 2 MiB) |

### 16.2 Display scan-out and the KMS card

- **Adoption.** The card (`drivers/gpu/amd/kms`, over `drivers/gpu/amd/amdgpu/src/rdna2/flip.rs`) registers only if the firmware's
  display is running (timing generator on, surface at the start of video memory) and the console's framebuffer
  is the start of this device's BAR0; with another GPU as the boot display it does nothing. `hw.drmn.kms` is on
  unless set to 0. The device registers as `dri/card1` and retires the firmware framebuffer card.
- **CPU path.** BAR0, granted through `AttachCx::mmio_bytes_console`: a prefetchable resource the console's
  framebuffer lies wholly inside, with no other sensitive range overlapping, mapped write-combining. Writes
  need the host-data-path flush before the display reads them.
- **A flip** writes the surface address (high half, then the low half that latches it,
  `HUBPREQ0_DCSURF_PRIMARY_SURFACE_ADDRESS_HIGH` `0xeb2c` and `_ADDRESS` `0xeb28`) with the flip-type bit, and
  polls the flip-pending bit; it takes 3 to 10 ms and never blanks the panel. A commit **copies** the client's
  pixels (forced opaque) into the back one of two video-memory surfaces and flips to it, **unless the buffer
  is the firmware's surface exactly** (the plane at the corner, 1920x1080, pitch 7,680, offset 0): then it is
  shown in place (§16.14). A plane smaller than the screen is refused.
- **Frames complete on a thread.** `Kms::vblank` takes the thread's `Sleepable`: sending a
  flip-complete event locks the kqueues watching the file, which an interrupt filter may not. A
  driver with a frame interrupt calls it from the interrupt thread, as FreeBSD's LinuxKPI runs
  these handlers (`lkpi_request_irq`). The Linlon driver has a thread handler alone; the AMD filter
  drains the interrupt ring, counts frame starts and leaves their completion to the thread.
- **Vertical blanking** comes from the display's frame-start interrupt (§16.3); the core's timer is the fallback
  while the interrupts are off. Measured 59.998 Hz against the mode's 60.000 Hz.
- **The console comes back.** Turning the controller off, or the last client on the card's own node closing
  (`DrmDriver::last_close`; render-node files do not count), scans the console's surface again. `stop` does so
  for every detach reason except `Shutdown` and `Reset`, across which the last frame stays.
- **The panic path.** `DrmDriver::panic_restore` (default: nothing) runs for every registered card from
  `drm::panic_restore()`, which the panic handler and fatal-trap report call after the other processors are
  stopped and before anything is printed. The Radeon's takes no lock and waits for nothing: two register writes
  pointing the display at the firmware's surface. Host and QEMU tests cover it; on the board
  `dev.drmn.1.panic_restore` showed the console after a client held the screen.
- **Modes and the monitor.** The connector reads the monitor's EDID over the DDC engine at attach
  (`Amd::read_sink`, `sink.rs`) and offers those modes of its table of seven CTA-861 modes (codes 16, 31, 4, 19,
  3, 18, 1: 1080p60/50, 720p60/50, 480p, 576p, 640x480) that the EDID lists, the native one preferred when the
  card can set it, else 1080p60; no usable EDID gives the whole table. The matching includes the pixel clock
  (1080p25 has the totals of 1080p50). `dev.drmn.<unit>.sink` shows the result. The plane takes a size equal to one of the
  modes' at the corner and copies exactly that size into the surface, whose pitch stays 1920 pixels; a mode-set
  commit calls `Display::set_mode` and turning the controller off sets the firmware's mode again.
- **Hot-plug** (`drivers/gpu/drmn/src/amd/rdna2/hotplug.rs`, `drivers/gpu/amd/amdgpu/src/rdna2/hpd.rs`; 08 section 4.3). A kernel thread
  (`amd-hpd`) reads the line's sense (`HPD0_DC_HPD_INT_STATUS` `0x14f50` bit 1; `0x12` with the Dell connected)
  every 250 ms and needs four agreeing reads (one second) to call a change. **Unplugged:** the EDID is
  forgotten and `Connector::detect` says disconnected (`Display::connected`). **Plugged in:** the EDID is read
  again, so the offered modes follow the new monitor (the connector and the controller's check ask the display
  for the current list each time), and **the link is trained again**: `Amd::relink_now` runs the way off and on of
  a clock change (transmitter off, pixel clock, stream setup, front end reconnected, transmitter on) at the
  mode running (`current_vic`), loading the display firmware first if it is not up. Without that, a replugged
  monitor shows the right text through green noise, as photographed on the X870E. A line that reads
  disconnected when the watcher starts (not wired) is left alone and the connector stays connected. User space
  is told with the notification drm-kmod sends (`drm_sysfs_connector_hotplug_event` in `AbyssBSD/kmod/drm`):
  `!system=DRM subsystem=CONNECTOR type=HOTPLUG cdev=dri/card<N> connector=<connector id>`, sent after the link
  is trained again. libudev-devd turns it into a "change" event, which wlroots takes as a hot-plug (FreeBSD's
  linuxkpi makes `kobject_uevent_env` do nothing, so this is the only path). The line's interrupt (IH client 4, source 9, the line in
  the entry's first data word; `INT_CONTROL` at `0x14f54`, enable bit 16, acknowledge bit 0, polarity bit 8)
  wakes the watcher at once: the handler acknowledges and flips the polarity to the opposite of the filtered
  sense (`INT_STATUS` bit 4), the interrupt being level-type, and re-arms after a chip reset (`Irq::restart`).
  The watcher also looks every second, so a lost interrupt costs a second; a changed sense must hold for half a
  second. The other four lines are read once a second and a change is logged (no other connector is wired on
  the boards we have).
  Verified on the X870E: unplug and replug of the HDMI cable (disconnect and connect logged, EDID read, link
  retrained, the console normal afterwards), and with Sway 1.12 (gles2, render node) running: wlroots logs both
  "udev event for card1 (change)" and its hot-plug scans, turns the output off on unplug, sets a mode on replug,
  and Sway's picture comes back normal.
- **Verified:** `tests/graphics/kmsflip.c` (raw ioctls) sets each mode and flips between two patterns; Sway 1.12
  with the pixman renderer, `foot` and glmark2 run on it (`tests/graphics/accept-x86_64-amd-display.png`); a
  ten-minute Sway soak ran 42,048 frames with no overflow.

### 16.3 Interrupts, translation hubs, doorbells

- **Interrupts.** `vgapci` enables one MSI message (`hw.vgapci.msi`, on by default), turns bus mastering on and
  calls the sink the GPU driver registers (`vgapci::InterruptSink`). The interrupt handler's ring (64 KiB,
  2,048 entries, write-back slot after it) is in video memory at BAR0 offset 128 MiB, addressed by its GPU
  address and not snooped; this works with both hubs' contexts off. `drivers/gpu/amd/amdgpu/src/rdna2/ih.rs` has the bring-up,
  the entry decoder and the drain (host tested: wraps, overflow restarts at the oldest entry, hostile pointers
  handle nothing). Entries: client 4 source `0x3c` is the display's frame start (`OTG0_OTG_GLOBAL_SYNC_STATUS`
  bit 0 enables, bit 4 clears); client `0x14` source 181 is the graphics fence; client 8 source 224 is the DMA
  trap. `dev.drmn.<unit>.irq` counts them. The read pointer is published through its doorbell (BAR2 byte
  `0xbc0`, `IH_DOORBELL_RPTR`).
- **Translation hubs** (`drivers/gpu/amd/amdgpu/src/rdna2/gmc.rs`; 05 section 5.1 order): both hubs get the GART's flat table,
  AGP off, a dummy page, the L1 buffer and a read-modify-write of the L2 so the firmware's ECO bits survive,
  context 0 on (`0x007ffe01`, L2 `0x00080e01`, L1 `0x00001d59`), the fifteen user contexts and the invalidation
  engines. The graphics hub (GFXHUB) is set up before the memory hub (MMHUB), which the display shares, and
  each step is checked by the frame counter still counting. The GART table is 2 MiB (1 GiB of GPU address
  space), every entry invalid, plus one dummy system page from a 44-bit DMA tag. Invalidation goes through
  engine 17 with the memory hub's semaphore taken around it.
- **Doorbells** (`drivers/gpu/amd/amdgpu/src/rdna2/doorbell.rs`): `RCC_DOORBELL_APER_EN`, the interrupt handler's range (dword
  `0x2f0`, two dwords) and the DMA engine's (RSMU range `0x500ef0`) programmed behind the NBIF index/data pair
  (`RSMU_INDEX` `0x50`, `RSMU_DATA` `0x54`, the index put back as found).
- **Differences from Linux's settings** that are left as the firmware set them: L1 TLB control `0x501`, fault
  control 2 (`0x20000`, `0xa0000`) and the AGP window registers.

### 16.4 The security processor and the engines' firmware

- **PSP** (`drivers/gpu/amd/amdgpu/src/rdna2/psp.rs`, `drivers/gpu/drmn/src/amd/rdna2/psp.rs`): the secure OS is already running at handover
  (`C2PMSG_81` nonzero; version register `0x420016`). The driver creates the ring (MP0 `C2PMSG_64`, `_67`
  write pointer, `_69` to `_71` address and size; 64-byte frames), loads the table of contents
  (`psp_13_0_5_toc.bin` from offset `0x100`, 1,536 bytes, command `0x20`) and sets up the trusted memory zone
  (`0x05`, flags 2): `0xa00000` bytes at `0xf41e000000` (physical `0x185e000000`). Every buffer is in video
  memory. Firmware files are read by `kernel/src/firmware_files.rs` from `/lib/firmware/amdgpu/` (decompressed
  from linux-firmware 20261019, checked against 02 section 11) on a kernel thread, because a sysctl writer
  cannot sleep. **Teardown** (03 section 9) destroys the zone (command `0x07`) then the ring
  (`DESTROY_RINGS` `0x00030000`); a chip reset needs it because the security processor survives a mode-2 reset.
- **Engines' firmware** (`drivers/gpu/amd/amdgpu/src/rdna2/gcfw.rs`, `drivers/gpu/drmn/src/amd/rdna2/gcload.rs`): the vendor containers give
  twelve images in the security processor's order (SDMA0, CE, PFP, ME, MEC1, MEC2, the restore lists CNTL, GPM,
  SRM, IRAM, DRAM, RLC_G), each loaded through the staging buffer, then the start-autoload command. Size
  vectors (SDMA 33,792; CE 263,040; PFP and ME 263,168; MEC 267,440; RLC_G 25,088) are checked on the vendor's
  files (`AMDGPU_FIRMWARE_DIR`). The autoload finishes with `RLC_RLCS_BOOTLOAD_STATUS` `0xc0000001` and
  `CP_STAT` 0; the command processors stay halted until released. At handover the graphics engines are not
  started (`RLC_GPM_STAT` `0x00f40016`, `RLC_CNTL` 0, all processors halted).
- **Power firmware (SMU)** (`drivers/gpu/amd/amdgpu/src/rdna2/smu.rs`): mailbox through `PCIE_INDEX2`/`DATA2` (BAR5 `0x38`/`0x3c`),
  byte addresses flags `0x3b10024` (bit 0: running), message `0x3b10508`, response `0x3b10984`, argument
  `0x3b10988`; messages used: 2 version, 25 driver interface (5), 10 graphics device reset, 15 graphics clock,
  16 enabled features, 11/12/13 driver table address and transfer (the metrics table, id 7). No message is
  needed for graphics to run at the firmware's clocks (600 MHz idle, 2200 MHz loaded); GFXOFF is never allowed.

### 16.5 The display firmware, HDMI and mode setting

- **Display microcontroller** (`drivers/gpu/amd/amdgpu/src/rdna2/dmcub.rs`, `drivers/gpu/drmn/src/amd/rdna2/dmcub.rs`; 08 section 3.2): the
  platform's firmware is asked to stop, the unit is held in reset, the security processor loads the driver's image
  (type 51, 239,392 bytes), windows 2 to 6 (region 5), mailboxes and boot options are programmed, the unit
  released; `DMCUB_SCRATCH0` goes `0x42` to `0x43` (display firmware, mailbox ready). The picture never blanks
  through it. The security processor writes windows 0 and 1 itself at the platform layout's `0x0n00_0000` bases
  (not the `0x6000_0000` ones 08 section 3.2 lists). Commands go through inbox 1 (64-byte slots, the read
  pointer waited for); version `0x5003700`.
- **HDMI** (`drivers/gpu/amd/amdgpu/src/rdna2/hdmi.rs`): the audio encoder setup, endpoint configuration bracketed by the clock
  gating disable, the audio clock, the encoder's HDMI mode, the AVI info frame (`hdmi::avi_for`, checksums
  checked against the specification), packet controls, enable and unmute. The endpoint is written from the
  EDID's short audio descriptors, speaker allocation and basic-audio flag. **Sound works on the X870E** (a
  1 kHz tone through the Dell ST2421L's audio-out, heard clean; the monitor has no speakers of its own, its
  audio-out is a line-out): `drivers/sound/hda/driver` runs an output stream on the Radeon's controller (`hdac1`, 1002:1640)
  into its codec (`hdacc1`, ATI `0xaa01`; `hdaa1`: pins 3, 5, 7, 9 and 11, all digital outputs, each
  converter behind one pin; pin 3 and converter 2 are endpoint 0 and DIG0) as `dev.hdaa.1.tone` (§16.11). The
  order that works after a boot: `hdmi_audio`, `edid`, `hdmi` (display side), then the tone. Until `hdmi`, the pin
  senses no display; after it, pin 3 reads presence and a valid ELD. **Measured, closing two open questions of
  the specification:** the audio infoframe the codec writes through the pin's data island packet verbs lands in
  `AFMT_AUDIO_INFO0` (`0x170`: checksum `0x70`, channel count minus one in bit 8), so the display driver does
  not write it; and with the stream running `AFMT_STATUS` reads `0x40000010` (bit 4, audio enabled),
  `AFMT_AUDIO_PACKET_CONTROL` bit 0 (sample send) set, `HDMI_INFOFRAME_CONTROL0` bit 4 set and
  `AFMT_INFOFRAME_CONTROL0` 0. Which of the three clock-regeneration pairs the hardware picks for a 48 kHz
  stream is still not established (all three are programmed; 48 kHz works). **Audio follows the pixel
  clock:** a mode set redoes the audio clock module (the pixel clock in 100 Hz units) and the three clock
  regeneration pairs (`hdmi::acr_values`: the HDMI table's N and CTS for 25.175, 25.2, 27, 27.027, 74.25 and
  148.5 MHz, the formula N 4096/6272/6144 with CTS = clock x N / (128 x rate) for any other) when the audio
  side is set up; tones were heard clean at 1080p60, 720p60 and 640x480 on the X870E.
- **EDID over DDC** (`drivers/gpu/amd/amdgpu/src/rdna2/ddc.rs`): the display core's hardware I2C engine (08 section 4.7):
  arbitration, pin hand-over (all restored on every path), up to four transactions per run (segment pointer,
  offset write, read). `MICROSECOND_TIME_BASE_DIV` reads `0x00120218` rather than the `0x00120264` the
  specification's prescale of 500 expects; the driver tries 500, then the platform's value, and 500 works. The
  real EDID of the X870E's Dell ST2421L (`tests/corpus/x870e/abyssbsd/edid-hdmi-a-1.txt`) is the test vector in
  `drivers/gpu/common/edid`. The clock actually produced, the engine with the display firmware running, and SCDC are not measured.
- **Mode setting** (`drivers/gpu/amd/amdgpu/src/rdna2/timing.rs`, `modeset.rs`; sequence in `Amd::set_mode`): the timing
  generator's eight registers from 08 section 2.2 (they reproduce the GOP's 1080p60 exactly); `preflight`
  (live registers must be as 08 section 3.7 says), `plan`/`plan_retimed`, `stop`, `apply`, `start`;
  `snapshot`/`plan_restore` put the firmware's own values back exactly. With no pixel-clock change (1080p50,
  576p) only timing registers and the request fields change. With a clock change the sequence is the reference's:
  packets stopped, plane blanked, generator stopped, transmitter off (firmware command; over HDMI the generator counts with
  the transmitter's clock, so it stops first, as in AMD's driver), new pixel clock
  (`dmcub::set_pixel_clock`, header `0x10000280`, window 3 holding the video BIOS copy), timing and request
  registers, generator started with the plane still blanked, encoder in HDMI mode, encoder stream setup, stream
  controls, AVI frame, packet controls, transmitter on, **the encoder's front end reconnected after the
  transmitter-on command**, unblank. Findings the specification lacked: both transmitter commands clear the
  encoder's front-end connection (`DIG_FE_CNTL` to 0 and `DIG_BE_CNTL` bit 8), without the reconnect the monitor
  shows no signal while every other register looks right, and a `DIG_FE_CNTL` write reads back 0 until the
  generator runs. A pixel-clock change without the transmitter pair loses the signal and only a reboot (the
  platform firmware retrains the link) recovers it.
- **Verified on the X870E** (Dell ST2421L, user-observed): 1080p60, 1080p50 (50.332 Hz), 720p60 and 720p50
  (74.25 MHz), 480p (27 MHz), 576p50, 640x480 (25.175 MHz), each stable, each returning to 1080p60. Not done:
  modes above 148.5 MHz (§16.14) or interlaced (§16.14); a different active size beyond the plane's top-left crop; in-driver
  recovery of a lost signal; hot-plug.
- **A process rule from this work:** a display-changing command runs only after the user has agreed to it, one
  command at a time; never bundle one with its harmless pre-check.

### 16.6 The graphics, DMA and compute engines

- **Graphics block** (`drivers/gpu/amd/amdgpu/src/rdna2/gc.rs`, `pm4.rs`, `mqd.rs`, `kiq.rs`; 06): golden settings of GC 10.3.6
  (22 entries), per-VMID shader memory configuration, the clear-state buffer (949 dwords), the command processors
  released (a released processor is busy running its firmware; `CP_STAT` is not waited to idle). **The graphics
  ring runs only through the kernel interface queue (KIQ):** the KIQ is programmed directly on MEC2 pipe 1, then
  `SET_RESOURCES` and `MAP_QUEUES` map the graphics queue with its queue descriptor; with only the ring registers
  programmed the firmware reads a zero descriptor address and faults at address 0. Doorbell writes are 64-bit.
  The ring's write pointer is a **count that never wraps** (doorbell and poll word get the 64-bit count; the ring
  offset is the count modulo the size); a wrapped pointer stalls the ring at its first wrap.
- **User address spaces** (`drivers/gpu/amd/amdgpu/src/rdna2/vm.rs`: four-level tables in video memory): the ring switches a VMID's
  page table and flushes through packets (`gmc::ring_vm_flush`: root written low then high, request, wait on
  the acknowledgement, `PFP_SYNC_ME`). A page an indirect buffer is fetched from must be mapped **executable**
  (a fault leaves the fetcher stuck until reboot). Addresses with the top bit set stay sign-extended in packets
  and are masked for the page tables.
- **The job** is the reference's frame (06 section 10.4): pipeline sync, address-space flush, state loads
  (`CONTEXT_CONTROL`), frame control, indirect buffers, fences (`RELEASE_MEM` with the interrupt select),
  `SWITCH_BUFFER`, padded to 256 dwords. A client's own fence word is written by a small indirect buffer run in
  the job's address space (a ring-level write runs in VMID 0 and faults); kernel-reserved address space is the
  top 4 MiB, and the fence packets live at its top 1 MiB.
- **DMA engine 0** (`drivers/gpu/amd/amdgpu/src/rdna2/sdma.rs`, 07): reset pulse, ring registers (64-bit byte-offset pointers),
  doorbell range, translation settings, a self-test at start. Its job: previous fence, address-space switch (two
  register writes and an invalidation poll on engine 13), buffers each ending on an 8-dword boundary, fence and
  trap.
- **Compute:** eight kernel queues on the first micro engine (pipe `n mod 4`, queue `n div 4`, doorbell dword
  `6 + 2n`) mapped in one KIQ submission (`SET_RESOURCES` mask `0x03030303`); each answers a test write at start.
  The interface offers four slots (09 section 3.2); slot `s` is queue `s`, so a context's fence values keep the
  order of one ring. Queues 4 to 7, each the second on a pipe, are mapped but given to no client: a job on
  queue 4 did not finish while queue 0 was busy too (its ring read to the end, its fence never written), so two
  GPU clients hung each other and under Sway the GPU stopped taking work. The cause is not known.
  A compute job's handle carries its queue in the high half. The job is the graphics frame without the
  parser-only items, with the address-space switch on the ring's own invalidation engine (`4 + n`).
- **Fence interrupts:** `CP_INT_CNTL_RING0` time-stamp enable (bit 26) is set when the ring starts; the handler
  wakes a wait queue; `WAIT_CS`, `GEM_WAIT_IDLE` and the syncobj wait sleep on it with a 50 ms (render) or 20 ms
  (syncobj) timeout as fallback, so a lost interrupt costs latency, not a hang.

### 16.7 The render node and Mesa

The card has a render node (`dri/renderD<128+N>`, device `drm/<128+N>`; `drivers/gpu/drmn/src/amd/rdna2/render.rs`) that takes
rendering requests only: amdgpu interface 3.64 with `INFO`, `GEM_CREATE/MMAP/VA/OP/METADATA/WAIT_IDLE`, contexts,
buffer lists, `CS` (IB, fence and syncobj-out chunks), `WAIT_CS`, and synchronisation objects in `sys/drm`
(create, destroy, wait, reset, signal, the timeline requests, descriptors, `SYNCOBJ_EVENTFD`, and sync file export and import: §16.12 and §16.13). Mesa's `radeonsi` (ACO) initialises
through it and `glmark2-es2-gbm --off-screen` completes the whole suite on the Radeon 610M (score about 11,900
at the first run, terrain about 430 FPS); Sway's `gles2` renderer and its clients (jellyfish about 7,400 FPS)
draw on it, with the compositor importing every client's shared buffer
(`tests/graphics/accept-x86_64-amd-radeonsi-sway.png`; `tests/graphics/run-sway-gles.sh`).

Details a client depends on: libdrm on FreeBSD finds the device by `devname` (nodes `drm/<minor>` with
`dri/card<N>` and `dri/renderD<M>` as links, plus `hw.dri.<N>.busid` `pci:0000:7a:00.0` and `.modesetting`);
the context answer's id is its first dword; context query is operation 4; sharing is by PRIME (see §16.8).
Mesa does not use the compute and DMA rings by default; the interface offers them to what asks
(`tests/graphics/amdrender.c` runs a command buffer on graphics, DMA write and copy, and compute rings 0 and 3).

### 16.8 Reset, preemption and buffer sharing

- **Ring reset** (10 sections 1 and 4). A job with no progress for two seconds (noticed by whoever waits for
  it, or by a submission that finds its ring full) gets its ring reset and its jobs completed by writing the
  ring's fence word. Graphics: `CP_VMID_RESET` (descriptor inactive, request done, new descriptor, remap, the
  ring's start sequence). Compute: `UNMAP_QUEUES` with the reset action (queue seen inactive, remap). DMA: the
  engine's own reset (ring stopped, translation cache off, soft reset pulse, restart; the freeze step is left
  out because its registers are not in the specification). The context that made the last job reads as
  guilty; every context reads that a reset happened (`QUERY2` flags bit 0 and bit 2, hangs 1).
  `tests/graphics/amdhang.c` hangs each engine and checks the wait returns after 2.0 s, the state says so, and
  the engine runs a job afterwards.
- **Full chip reset** (`chip_reset`, `drivers/gpu/drmn/src/amd/rdna2/reset.rs`; 10 sections 3, 5 and 8): the flag is
  `BIOS_SCRATCH_3` (BAR5 byte `0x13c`) bit 29; the security processor's zone and ring are destroyed; PCI
  configuration is saved (`PciChild::save_state`) and bus mastering cleared; SMU message 10 with argument 2
  (mode 2) is sent; configuration is restored; `RCC_CONFIG_MEMSIZE` (dword `0xde3`) is polled; the **AtomBIOS
  ASIC-init table** is run by the interpreter (`drivers/gpu/amd/amdgpu/src/atom.rs`; the video BIOS image comes from the
  ACPI VFCT table, `drivers/gpu/amd/amdgpu/src/vbios.rs`, `Manager::acpi_table`; command table 0 with the boot engine and
  memory clocks from firmware-info data table 4, done when scratch 7 bit 9 is set); then interrupts, hubs,
  security processor, firmware, graphics, compute, DMA and the render fences are re-established (display
  last). The display keeps scanning out through it. The vendor video BIOS is never committed
  (`tests/corpus/x870e/vbios.bin` is git-ignored).
  Verified: six runs on the X870E, `amdrender` and glmark2 pass afterwards. **Open: the graphics runs at
  half speed after a reset** (terrain 202 FPS against 430). The processor is unaffected (`cpuspin.c`); the
  firmware reports the same clocks (2200 MHz graphics, 3300 MHz memory) and 100 % activity, but graphics power
  is 6.5 W against 64 W. It is not the video BIOS initialisation (`chip_reset_no_init` is the same), not GFXOFF
  (`smu_gfxoff_disallow`), and the graphics register dump matches a clean boot. Suspect a configuration the
  firmware sets only at power-on (shader array or work-group-processor enables).
- **Preemption.** The DMA engine's works (`sdma_preempt`). `UNMAP_QUEUES` is built for all four actions, but
  the firmware did not write the fence of "preempt without unmapping" on an idle compute queue with a video
  memory fence; the specification (10 section 4.3) says the reference uses that action only on the graphics ring,
  with preemptible buffers and a GART-mapped fence. Compute and graphics preemption are unverified and nothing
  preempts a job.
- **Buffer sharing.** A buffer made on the render node is exported as a descriptor and imported in a second
  file (same pages, writes cross both ways, a second import gives the same handle, the GPU writes through the
  importer's address space, the card's own node makes a framebuffer of it, the buffer outlives the exporter's
  handle): `tests/graphics/amdprime.c`.
- **User-mode queues** need a firmware scheduler this hardware does not have (09 section 1: user-queue mask 0);
  their requests (`0x16` to `0x18`) are refused as not supported.

### 16.9 Debug triggers

One-shot sysctls in `drivers/gpu/drmn/src/amd/rdna2/debug.rs` (`dev.drmn.<unit>.<name>`, written with 1; all left out by
`hw.drmn.debug=0`, on by default): reads (`discover`, `display`, `memory`, `vram`, `gc_probe`, `smu_probe`, `smu_metrics`, `fence_words`, `afmt_probe`, `ddc_probe`,
`mode_probe`, `vbios_dump`; and `sink` and `irq`, which are always present); bring-up pieces (`psp`, `gmc`,
`gmc_mm`, `interrupts`, `doorbells`, `dmcub`, `gc_fw`, `gc_ring`, `gc_vm`, `asic_init`); display (`flip`,
`mode=<code>`, `hdmi`, `hdmi_off`, `hdmi_audio`, `edid`, `link_reconnect`, `refresh`, `panic_restore`); and tests
that disturb the engines (`gc_hang`, `gc_fault`, `gc_preempt`, `sdma_preempt`, `chip_reset`,
`chip_reset_no_init`, `smu_gfxoff_allow`, `smu_gfxoff_disallow`). Anything that can hang the machine is run only after the user agrees; a hang is cleared by a
reboot (always set `BootNext` first so the board does not boot Fedora).

### 16.10 Not built

- Interlaced modes and pixel clocks above 148.5 MHz (§16.14); a clock action for deadline hints.
- Hot-plug events for connectors other than HDMI-A-1 (no other is wired on the X870E; their lines' senses are
  logged).
- Compute and graphics preemption verification; the wave-kill soft recovery; the DMA reset's freeze step.
- Scan-out in place for buffers that are not exactly the firmware's surface (other sizes, pitches, modes
  other than 1080p60); they are copied.
- Sound over HDMI through the sound engine (`/dev/dsp`, docs/AUDIO.md); the Navi 22 (Z690-A) bring-up; the half-speed-after-reset cause (§16.8).
- The compute rings' dependency wait through system memory, and buffers made whole at creation so a mapping does
  not fault page by page (both §16.15); the pool of video memory is 32 MiB.

### 16.11 HDMI audio: the stream half

`drivers/sound/hda/driver` plays through any HD Audio codec: `drivers/sound/hda/hw/src/stream.rs` has the stream descriptor registers, the
buffer descriptor list entry, the stream format word (`format(48_000, 16, 2)` is `0x0011`), the verbs that point a
converter at a stream (format, stream and channel, digital converter enable) and set a pin (output enable,
connection select, amplifiers, EAPD, the HDMI channel slots and the data island packet writes for the audio
infoframe), the infoframe's bytes and the tone. `drivers/sound/hda/driver/src/controller.rs` runs output stream 0 (descriptor
index = the input streams + 0, stream number 1) over a two-entry buffer descriptor list, polled with no
interrupt (`INTCTL` stays 0): `Controller::play` returns a `Playback` whose drop stops the stream.
`drivers/sound/hda/driver/src/tone.rs` chooses the output pin (a present digital pin first, with its capabilities and sense
asked again at that moment, since the display driver enables the endpoint after attach), follows the first
connection of each node to the converter, powers the path and opens its amplifiers, starts the stream, sets
the converter and (for HDMI) the pin, and logs a ladder: the codec's readbacks, the link position (19,200 bytes
in 100 ms is right at 48 kHz stereo), the wraps of the 30,720-byte looped buffer, the pin sense. Behavior
reference: FreeBSD 15.1 `hdac.c` (`hdac_stream_start`) and `hdaa.c` (`hdaa_audio_setup`).

`dev.hdaa.<unit>.tone` (write seconds, 1 to 20) runs it on a kernel thread. The kernel's audio test
(`hda_controller_codec_and_function_group`) plays it on QEMU's `hda-duplex` on both architectures and asserts
the position moves and the buffer wraps. `dev.drmn.<unit>.afmt_probe` logs the display's audio registers (reads
only) to run during a tone. This is the driver a `PcmHw` will wrap (docs/AUDIO.md §7.2, row 4); the sound
engine, `/dev/dsp` and mixer are not built.

### 16.12 Sync files

A **sync file** is a descriptor that holds fences and becomes readable once every one has finished
(`sys/drm/src/sync_file.rs`; `FileKind::SyncFile` in the kernel, `DTYPE` 18, `KF_TYPE_SYNCFILE`). It answers
`poll` (`POLLIN`) and `kqueue` (`EVFILT_READ`, data 1 when finished), has no `read` or `write`, and takes the
two `linux/sync_file.h` requests: `SYNC_IOC_MERGE` (a third descriptor for the fences of two, a fence held by
both counted once) and `SYNC_IOC_FILE_INFO` (the name, the status, the number of fences, and, on a second call
with room, one 72-byte record each). `SYNCOBJ_HANDLE_TO_FD` with `EXPORT_SYNC_FILE` gives one for the fence in a
syncobj (an empty one is `EINVAL`); `FD_TO_HANDLE` with `IMPORT_SYNC_FILE` puts a sync file's fence in the
named syncobj, or a new one for handle 0.

The wake-up is a new `Fence::register(&Arc<dyn Wake>)`: a fence that can say when it may have finished takes the
waker and wakes it from thread context; the sync file looks again and either tells its pollers and knotes or
asks again. The Radeon's `JobFence` hands the waker to the `Render`, whose thread `amd-fence` (started on the
first one, gone after a second idle) sleeps until the fence interrupt bumps a counter, with a 50 ms timeout as
the fallback, wakes the wakers, and looks for a hung ring (`hang_check`) on every engine, so a job that never
finishes is reset even when only a sync file waits for it. Tests: `sys/drm` host tests (five: poll and wake,
merge, export and import, merge and info requests), and `tests/graphics/amdsync.c` on the X870E: a 3,000-packet
job's sync file is pending at once and readable within 2 s, kqueue reports it, two merge into one with two
fences that becomes readable and describes itself with status 1, an import is waited for as a syncobj, and
the refusals (a plain syncobj descriptor, an empty syncobj, a bad descriptor) are the errors above.

### 16.13 Timeline objects, object descriptors, eventfds and dma-buf fences

- **Timeline objects** (`sys/drm/src/syncobj.rs`). A syncobj is binary (one fence, point 0) until a point above 0
  is put in: then it is a timeline, a map from 64-bit point to fence whose points only grow (`EINVAL` for one that
  does not). A point is finished when its fence and every earlier one is, as a fence chain is. Requests:
  `TIMELINE_SIGNAL` (0xcd), `TIMELINE_WAIT` (0xca, with `WAIT_ALL`, `WAIT_FOR_SUBMIT`, `WAIT_AVAILABLE`), `QUERY`
  (0xcb: the last finished point, or with `LAST_SUBMITTED` the last put in; a binary object is at 0), `TRANSFER`
  (0xcc: the fence at a source point to a destination point, waiting up to 10 s for a submission with
  `WAIT_FOR_SUBMIT`), and `HANDLE_TO_FD`/`FD_TO_HANDLE` with `TIMELINE` for a sync file at a point. The
  capability `DRM_CAP_SYNCOBJ_TIMELINE` is 1. A point past the last waits for submission only with the flag.
- **A descriptor for the object itself** (`FileKind::SyncObj`, `DTYPE` 19, `KF_TYPE_SYNCOBJ`): `HANDLE_TO_FD`
  without flags exports the object, and `FD_TO_HANDLE` in another file (or another process) names the same one,
  so a signal through either handle is seen through the other. It has no `read`, `write` or `poll`.
- **`SYNCOBJ_EVENTFD`** (0xcf, allowed on the render node): when the fence at a point has finished (or is
  there, with `WAIT_AVAILABLE`, even on an object that has none yet) one is added to the eventfd. It rides on
  `Fence::register` for the fence and on a list of waiters for the next fence put in the object
  (`drm::Signal`, which the kernel's `Eventfd` implements).
- **dma-buf fences.** Every buffer has a `Reservation` (`sys/drm/src/resv.rs`): fences by use (write or read) and
  whether they came from outside. `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (`_IOWR('b', 2)`) gives a sync file of the
  fences someone who will read (the writers') or write (all) has to wait for; `IMPORT_SYNC_FILE` (`_IOW('b', 3)`)
  adds a sync file's fence as a reader's or a writer's, marked external. The Radeon's `CS` keeps the buffer
  handles of each buffer list (`BO_LIST` create and update read them), puts the job's fence on every buffer of its
  list as a write fence, and before it runs waits for the fences of the objects it names and for the external
  fences on its buffers.
- **Command submission chunks:** `SYNCOBJ_IN` (4) and `SYNCOBJ_TIMELINE_WAIT` (8) are waited for before the job
  runs (an object or point with no fence is `EINVAL`, as for the reference); `SYNCOBJ_OUT` (5) and
  `SYNCOBJ_TIMELINE_SIGNAL` (9) take the job's fence, and a point that does not follow the last is refused
  before the job runs.
- **The fence notifier** looks for a hung ring only on engines that a registered fence is on, so an idle
  engine's last job is never taken for a hang (the first version looked at all and reset idle rings).
- **Tested:** 11 `sys/drm` host tests for these (timeline signal, wait, query, transfer, point export and import,
  object descriptors, the eventfd's three paths, the dma-buf requests), and `tests/graphics/amdsync.c` on the
  X870E, which adds to §16.12's checks: an object descriptor (a signal seen through the other handle), a
  timeline job (a point signalled by a job, waited for, queried, a point that does not grow refused,
  transferred to a binary object), an eventfd signalled when a job finishes and when a fence arrives, and a
  dma-buf whose job fence is exported as a sync file, imported back and exported again; three runs in a row
  with `amdrender`, glmark2 (terrain 425 FPS) and `amdhang` unchanged.

### 16.14 Scan-out in place, ordering, deadlines, modes and link health

- **Scan-out in place** (`drivers/gpu/amd/amdgpu/src/rdna2/scanout.rs`, `drivers/gpu/drmn/src/amd/rdna2/kms.rs`, `drivers/gpu/amd/kms`; 08 section
  2.3.1). The display hub's context 0 is programmed as a copy of the GART (`DCN_VM_CONTEXT0_CNTL` `0xe864` 0,
  start 0, end `0x3ffff`, base `0xe868`/`0xe86c` the table's physical address with VALID, the low half last and
  polled; `HUBPREQ0_DCN_VM_MX_L1_TLB_CNTL` `0xec0c` = `0x19`), once, after the hubs are set up. A buffer that is
  exactly the firmware's surface (`in_place_fits`) has its pages mapped into one of two 16 MiB slots of the GART
  (at `0x2000_0000` and `0x2100_0000`; entries valid, system, readable, writeable, executable, **uncached and
  not snooped**), written back from the processor's caches (`DmaMemory::clean`, which is now `clflush` on x86),
  the hubs' VMID 0 invalidated, and the surface address flipped to the slot's GART address. The slot not on
  show is the one written. The `Gem` is held (its pages with it) until the display has moved off it; the console
  restore and the panic path write the firmware's surface address as before, and the copy path takes every
  buffer that does not fit. Verified on the X870E: a gradient from 8 MiB of system memory
  (`dev.drmn.1.scanout_test`, no hub fault, 180 frames in 3 s), then Sway 1.12 with the glmark2 jellyfish
  (13,661 pictures shown in place by `dev.drmn.1.scanout`), drawn correctly, console back on exit. Open: the
  specification's start of the display's rIOMMU and the programming of context 15 are not needed on this board;
  buffers of other sizes or pitches, and modes other than 1080p60, are still copied.
- **Cross-ring ordering.** A reservation entry carries the ring that owns the fence (or `EXTERNAL`); a job waits
  for the unfinished fences on its buffers except those of its own ring (which orders its own jobs). The buffers
  come from the `BO_LIST` entries or, as Mesa sends them, the inline `BO_HANDLES` chunk (`render` sysctl: 1,722
  of 1,811 submissions in a glmark2 run). `tests/graphics/amdsync.c`: a long graphics job and then a compute job
  on the same buffer, 20 of 20 times the first job is finished when the second submission returns (0 of 20 with
  no list).
- **Deadline hints.** `WAIT_DEADLINE` (flag 8, the `deadline_nsec` after the padding of both wait layouts;
  other flags are `EINVAL`) tells each unfinished fence the deadline once (`Fence::set_deadline`). The Radeon
  counts them (`render` sysctl) and has no clock to raise: the power firmware runs the engine at its top clock
  (2,200 MHz) under load.
- **Hot-plug** is by interrupt (§16.2), and the watcher also keeps a link's health.
- **Lost-link recovery.** Once a second, if the link was healthy since the last mode set, the encoder's FIFO
  (`DIG_FIFO_STATUS` `0x15544`: bit 29 calibrated, bit 0 level error; `0x22099000` healthy) is read; three bad
  looks in a row train the link again (`relink_now`), up to three times, then it is left alone and logged.
  `dev.drmn.<unit>.link_break` (the transmitter off through the display firmware) makes the test: the driver
  found the link down within 3 s and brought the picture back. The recovery uses the working link's saved front
  end connection (a link already taken down has none; the first version restored an empty one and stayed blank).
- **Interlaced modes: not supported.** DCN 3.1.5 has no progressive-to-interlace converter and the HUBP no field
  fetch (08 section 3.7.9, which also records that the reference never drives interlace and leaves the field
  line values, the second field's half line and the per-field fetch open); the panel's 1080i, 480i and 576i
  modes would need the surface address switched every field by software with the field timing of an unverified
  register path. The card does not offer them.
- **Pixel clocks above 148.5 MHz: not built, unverified.** The sink on the X870E (a Dell ST2421L) takes at most
  1080p60, and no other display is available; a 4K mode would also need larger surfaces than the card makes
  and, above 340 MHz, the SCDC scrambling handshake (08 section 3.7.8). Nothing was run for it.

### 16.15 Performance against FreeBSD `drm-kmod` (the X870E, Radeon 610M)

Measured on the same board against stock FreeBSD 15.1 with `drm-612-kmod` 6.12 and Mesa 26.2.2 (`radeonsi`,
glmark2 2023.01), the same glmark2 and `tests/perf/graphics/drmbench.c` binaries on both
(`tests/perf/graphics/README.md` says how; the raw runs are in `results/`: `abyss-start-*` before, `abyss-gl-*`
after the changes below but the write-combined buffers, `abyss-wc-*` after them, the table's "now"). `drm-kmod` is the baseline of G5
and of M-G.6.

| | start | now | FreeBSD |
|---|---|---|---|
| glmark2 score, three full runs | 9,913 / 9,934 / 9,931 | 11,879 / 11,872 / 11,873 | 10,796 / 10,729 / 10,938 |
| geometric mean of the 32 tests' frames per second against FreeBSD | 0.928 | **1.082** | 1 |
| `drm.submit.gfx`, submit and wait (ns) | 13,077 | 7,580 | 7,570 |
| `drm.submit.gfx.batch`, per job of 1,000 queued (ns) | 7,900 | 3,430 | 7,700 |
| `drm.submit.compute` (ns) | 50,029,499 | 8,096 | 7,575 |
| `drm.submit.compute.batch` (ns) | 50,070 | 33,240 | 7,570 |
| `drm.fence.signalled`, a wait on a finished job (ns) | 888 | 119 | 139 |
| `drm.bo.create4k` / `create1m` (ns) | 1,341 / 81,115 | 1,256 / 82,555 | 2,196 / 37,147 |

What the gap was, and what closed it. The cost of reading across the bus into video memory (about 0.7 us for
one word, more when the engine is busy) was behind most of it:

- **The compute rings had no fence interrupt.** Only graphics ring 0's end-of-pipe interrupt was enabled; the
  four pipes of the first micro engine (`CP_ME1_PIPE0_INT_CNTL` at `0xc214`, bit 26, from the vendor's MIT
  register header) were not, so a compute job's waiter was woken by the 50 ms poll: 50 ms per compute job.
- **The fence words are in system memory** (`drivers/gpu/drmn/src/amd/rdna2/gart.rs`, `Fences` in `gcring.rs`): one page,
  entered in the GART at `0x3000_0000` (snooped), each word 64 bytes apart. A wait read the word four or five
  times, each a read of video memory. (The spacing matters: a hung graphics job's fence packet, run when its
  queue is reset, writes its value 16 bytes past its address; with the words 4 bytes apart that landed in a
  compute ring's word, which then looked finished. `amdhang` followed by `amdrender` found it.)
- **The interrupt handler's ring and its write-back word are in system memory** (GART `0x3100_0000`): the
  handler read the write pointer and eight dwords of the entry from video memory, about 6 us per fence
  interrupt before the waiter woke.
- **A submission** no longer reads and flushes video memory more than it must: one flush for the packets and the
  poll word instead of two, the read pointer looked at only when the cached bound (`Room`) says the ring may be
  full, the user fence's read back dropped (the ring's flush completes it), a full ring polled every 20 us
  rather than every millisecond, and a compute job's wait for the previous job's fence left out when the
  processor already sees that job finished.

- **Write-combined buffers, read without snooping.** Mesa asks for `AMDGPU_GEM_CREATE_CPU_GTT_USWC` on most
  buffers (346 of 479 requests in a glmark2 run, 794 MiB): the processor only writes them. Such a buffer's
  pages are now mapped write-combined for the processor (`Placement` write-combine; `Object::set_write_combining`,
  and each page is written back out of the caches when it is made, `PageOps::uncache`, because the direct map
  alias is write-back) and read by the engines with the PTE's snoop bit clear, as `drm-kmod` does. `bump
  high-poly` went from 6,904 to 9,080 frames per second (FreeBSD 8,717). A first attempt that cleared the
  snoop bit of every large buffer with the processor's mappings still write-back made the engines read stale
  command buffers: the two sides have to change together.
- **A pool of video memory for buffers** (`drivers/gpu/drmn/src/amd/rdna2/vram.rs`: 32 MiB, from 224 to 256 MiB of the 512,
  first fit; `Object::device_at`, `Gem::new_device`): a buffer asked for in video memory *and* marked local
  (`AMDGPU_GEM_CREATE_VM_ALWAYS_VALID`, not shared) lives there, mapped write-combined for the processor,
  cleared when made, addressed by the engines as video memory, not exportable (`EOPNOTSUPP`) and not scanned
  out. `tests/graphics/amdvram.c` checks it on the board. Mesa 26 on this card sends the local flag for 2
  requests of 479, so a glmark2 run uses the pool for nothing; 241 requests ask for video memory unmarked.
  Creating one costs 453 us (the clearing, a word at a time across the bus).

- **Address-space switch and translation flush only when needed.** Every job wrote its address space's page-table
  base and flushed every translation cache level (`0xf << 19 | 1 << 23`) before it ran; the job after it then walked
  the page tables again. A job now does neither when the engine's last job was in the same address space and no
  mapping was changed, removed or reset since (`Render::vm_check`; the `render` sysctl counts both: 34 switches
  and 357,264 skipped jobs in a run). This was the largest single gap: `shadow` 8,114 to 8,942 fps, `desktop
  shadow` 5,980 to 6,962, the glmark2 mean 10,971 to 11,852. The lead came from the specification's account of
  when the reference flushes (05 section 5.4: a new or reassigned address space, a mapping removed or moved, a
  reset; a new mapping into unused space needs none). Measured by comparing against the FreeBSD run, with the
  clocks, memory placement and page-table setup ruled out first.

- **Large pages for the translation cache.** A buffer's pages were scattered single frames (268 of 37,251 mapped
  pages happened to be aligned runs), each page table entry its own cache entry. A buffer's pages are now made, when
  the client maps it, as the largest aligned runs of consecutive frames up to 2 MiB (`Object::populate_runs`,
  `PageOps::alloc_block`, `PhysAllocator::alloc_block_as_pages`, each page still freed alone), and the page-table
  builder gives each run that is aligned in the address space and in memory the entry field `FRAGMENT` = log2 of
  its pages (`Space::map`; the specification, 05 section 3.3: the cache holds the run as one entry and assumes the
  frames consecutive, so only a physically contiguous, aligned run may have it). 37,222 of 37,251 pages are in
  fragments in a glmark2 run. `refract` 882 to 943 fps, `shadow` 8,942 to 9,074 (FreeBSD 947, 9,186), the glmark2
  mean 11,852 to 11,875. (The 2 MiB entry that needs no page table, `PDE_IS_PTE`, is not used.) Tried and dropped:
  not waiting for the previous job before the next on the graphics ring (no change); the specification says the
  reference does not, and relies on the end-of-job cache write-back and the client's own packets.

Where AbyssBSD is still behind (ratio of frames per second): `buffer` (map update) 0.97 and `shadow` 0.99; every
other test is at or above FreeBSD. Open, in this order:

1. **Render targets in video memory: tried, no effect (and not needed).** The pool (`vram.rs`) is 32 MiB, not the 248 first
   thought: the processor's window onto video memory (BAR 0) is 256 MiB, the driver's own structures take the
   first 224, and a buffer past the window cannot be mapped (the first build placed buffers up to 472 MiB and
   `refract` failed at once; a placement outside the window now falls back to system memory). With every
   request for video memory the pool could serve placed there (42 buffers in a `shadow`/`refract`/`desktop
   shadow` run, exportable, scanned out in place from video memory) `shadow` stayed at 8,114 frames per second
   (FreeBSD 9,186), `refract` at 876 (947) and `desktop shadow` at 5,980 (6,346). Placement is not the gap; that
   variant was dropped (the pool takes only buffers marked local, as before). The power firmware shows the
   graphics clock at 2,200 MHz and the memory clock at 3,300 MHz under `refract`, and FreeBSD's read the same
   (2,200 / 3,300 MHz, 1,425 mV graphics, 1,290 mV SoC, 99% load). The gap was the translation caches, not
   placement or clocks (the two items above: the per-job flush and the pages' runs).
2. `drm.bo.create1m` is 2.2 times slower: a mapping's pages are made one write fault at a time (FreeBSD makes the
   buffer whole at creation and maps neighbors).
3. `drm.submit.compute.batch`: 1,000 jobs queued behind each other wait for the previous fence, which the engine
   polls in system memory (33 us a job against 8 us when the word was in video memory); a job queue that is
   shallow is unaffected. A compute job could wait on a copy of the word in video memory.
4. **Sway with the `gles2` renderer did not start**, and now does: wlroots commits with an explicit-sync fence now
   that the render node advertises native fence sync (§16.12), and the planes had no `IN_FENCE_FD` property
   (`Plane 2 is missing the IN_FENCE_FD property`, then `Backend commit failed`). Each plane now has it
   (`sys/drm/src/atomic.rs`: a signed range, the atomic call turns the descriptor into the sync file's fence and
   waits for it, up to 10 s, before the commit; it is never held in the state and reads back -1). Verified on the
   X870E: Sway 1.12 with `gles2` and the glmark2 jellyfish, drawn correctly (watched), 1,759 frames scanned out
   in place in 30 s. Not built: `OUT_FENCE_PTR` on the display controller (wlroots goes without).

The regression programs (`amdrender`, `amdsync`, `amdprime`, `amdhang`) pass on the final build, and the host
tests, `cargo xtask check` and the x86_64 and aarch64 boot cases do. The hot-plug interrupt, whose ring is now in
system memory too, was not exercised again (frame-start and fence entries do come through it).


## 17. Panthor on the Sky1 (M-G.5)

The Immortalis-G720 (`CIXH5000`), written from the clean-room specification in
`~/Projects/OS/chinese-wall/specs/panthor` (section 11 for the Sky1). Nothing permissive covers it:
FreeBSD's base has no Mali driver, and the board's FreeBSD runs the drm-kmod port, which is not
read.

**What the board's FreeBSD showed** (`tests/corpus/opi6p/freebsd/dmesg.boot.txt`, 2026-11-09), which
settles three of the specification's open questions:

- `GPU_ID` = `0xC8700008`: architecture 12.8, revision 7, product major 0, version 0.0, status 8
  (11 §11.1 left the revision fields open);
- `L2_FEATURES` `0x8130306`, `TILER_FEATURES` `0x809`, `MEM_FEATURES` `0x301`, `MMU_FEATURES`
  `0x2830` (48-bit GPU addresses, 40-bit physical), `AS_PRESENT` `0xff` (eight address spaces);
- `shader_present` `0x550555` (all ten cores, no harvesting), one L2 slice, one tiler (11 §11.9);
- the `arch12.8` firmware reports **interface 3.13.0** (11 §11.3): below 4.0, so the board uses the
  older endpoint-request and halt layouts. The driver still keys them on the version it reads;
- the core clock at 900 MHz.

**Platform facts from the DSDT and IORT** (`tests/corpus/opi6p/freebsd/acpidump-dt.txt`): the GPU has
no IORT entry, so it is not behind the SMMU (its own MMU walks physical addresses, up to 40 bits);
`_CCA` is 1, which specification 11 §11.7 says is wrong for sharing with the display, so CPU-side
memory is treated as non-coherent. Its `power-supply`, `GPUP` (`CIXH5001`), is a device holding
one power resource whose `_ON` sets RCSU `PGCTRL` bits 2 to 12 and runs the SRAM memory repair
(`DMRP`, through the RCSU window's start); the power domain (SCMI domain 21 on Trusted Firmware's SMC
agent, shared memory at `0x84380000`, in reserved memory) has no AML at all (Sky1 SoC specification
01 §1.3). Clocks
`gpu_clk_core` (31), `gpu_clk_stacks` (32), `gpu_clk_200M` (272), `gpu_clk_400M` (30); resets
`gpu_reset` (9) and `gpu_rcsu_reset` (119). The `pbha` data extension's `int_id_override` pairs pack
into the specification's `SYSC_ALLOC` words.

**Steps.** Each ends on the board, with the boot that first powers the GPU announced beforehand (a
hang costs a power cycle):

1. `drivers/gpu/arm/panthor/hw`: the register map, identification, soft reset, L2 power, cache flushes, interrupt
   blocks, and the Sky1's harvesting and system-cache values, host-tested against a model. **Built.**
2. `drivers/gpu/arm/panthor/driver`: the ACPI glue. Exit: `panthor0` attaches with FreeBSD's description and
   reports the identification above. **Met (2026-11-25):** the boot log's identification lines are
   FreeBSD's word for word (`Mali-G720-Immortalis id 0xc870 major 0x0 minor 0x0 status 0x8`, the
   feature words, `shader_present=0x550555`), with the core clock at 900 MHz, and the soft reset
   completes. What it took:
   - `sky1_pd0`, the SMC agent's power domains: the platform description names the agent and the
     GPU's line to it, `acpi0` adds it, and the kernel grants its one SiP call. On the board it
     reports 22 domains, the running display's DPU4 on and the others off, and the GPU's domain
     already on at boot;
   - `sky1_gpupwr0` for `GPUP`, so the GPU's power edge to it is served (the framework brings it
     to D0; its `_STA` already said on, so its `_ON` did not run). The GPU's kbase-only
     references (`protected-memory-allocator`, `physical-memory-group-manager`, `tzgt`) became
     optional edges: nothing serves the two managers;
   - the order: domain, clocks, `gpu_reset` pulsed 20 µs, `PGCTRL` bit 0 (`0x3e77000` to
     `0x3e77001`), then the GPU. The RCSU is mapped shared with firmware (`GPUP`'s AML uses it).
   Interrupts are not claimed yet; nothing has unmasked them.
3. Address space 0, the firmware image (`arm/mali/arch12.8/mali_csffw.bin`, installed on the
   board, never committed), and the MCU boot. Exit: interface 3.13.0 read back. **Met
   (2026-11-25), on the first try:** `panthor0: CSF FW using interface v3.13.0, Features 0x10
   Instrumentation features 0x71`, FreeBSD's line, and the firmware takes the global configuration
   and answers a ping. Eight command-stream groups of eight streams, 128 work registers. What runs:
   - `drivers/gpu/arm/panthor/hw`: the image parser (05 §5.2; on Arm's file, 8 sections and 1 protected one
     skipped, git sha `95a25d71…` as FreeBSD logs it), the page tables and attribute words (04,
     the non-coherent values), and the interface discovery, global configuration and ping (05 §5.4
     to §5.6). 34 host tests; the real image is checked when `PANTHOR_FIRMWARE` names it;
   - `drivers/gpu/arm/panthor/driver`: the system-cache words and the coherency protocol (ACE-Lite; the GPU does
     not report the shareable-cache bit, so `0x0`), the L2 up, the sections in non-coherent DMA
     memory within the GPU's 40-bit reach (the root table landed at `0x80_6c69_5000`), slot 0,
     `MCU_CONTROL` auto, and the boot signal polled in the JOB block's raw status (no interrupt
     handler yet);
   - the boot runs on the driver's thread when `dev.panthor.0.mcu_boot` is set to 1, never at
     attach, as `drmn`'s stages do; `dev.panthor.0.mcu` reports the state. The image is read from
     `/boot/firmware/arm/mali/arch12.8/` (FreeBSD's place for it), through the kernel's firmware
     reader. To install it on the board's AbyssBSD root: copy it from the board's FreeBSD (same
     path) — it is Arm's, redistributable, and not in this repository.
   Not yet: the JOB, MMU and GPU interrupts; the watchdog ping; halt, suspend and recovery.
   Detach (and shutdown) stops a running MCU before its memory goes: the JOB block masked,
   `MCU_CONTROL` 0 and seen 0, the caches flushed and slot 0 unbound, the L2 down; if the MCU does
   not stop, the memory is kept rather than freed under it. A failed boot after slot 0 is bound
   does the same.

   Open:
   - **`GPUP`'s order against the domain.** On this board the firmware leaves both the domain and
     `GPUP`'s power resource on, so `_ON` has never run here. Were `_STA` to read off,
     `sky1_gpupwr0` would run `_ON` (power gates and the memory repair) before panthor votes the
     domain on: whether that order is right is not established (a question for the wall).
   - **A crash leaves the MCU running.** A panic or a watchdog reset skips detach, so slot 0
     stays bound across a warm reset into the next system (FreeBSD by default). Whether FreeBSD's
     driver then initialises the GPU has not been tried.
   - **Memory attributes for user address spaces.** Slot 0 uses specification 04's generic
     non-coherent `AS_MEMATTR`; 11 §11.7's vendor rule maps GPU memory non-cacheable. Fine for the
     firmware's own sections; to decide before user memory is mapped.
4. The global, group and stream interfaces; the scheduler; tiler heaps; buffer objects. Exit: a
   job runs and its fence signals, and a faulting job is contained. **Met (2026-11-25)** with
   `tests/graphics/panthor/pt_job.c`, a client with raw ioctls and no Mesa. It sets up a VM, two
   buffers, and a group of one queue. A three-instruction stream adds 5 to a word in a buffer,
   and a syncobj is signalled and waited on. Then, with `fault`, a stream at an unmapped address
   runs. Over three rounds: each job signals and its word reads 5; each fault is caught (`MMU
   fault on address space 1`, stream fatal `0x10148`), and the group reports state 2 with fatal
   queue 1. The fault's job still signals its fence, and the next group runs on the same address
   space. What runs:
   - `drivers/gpu/arm/panthor/hw`: the ring's instructions (07 §7.4.5) and the 16-instruction kernel job around
     a user stream (07 §7.4.3); the group and stream interface blocks, the request and
     acknowledge words, and a group's start and stop (06, 07); page-table unmapping.
   - `drivers/gpu/arm/panthor/driver`:
     - the JOB, MMU and GPU interrupts, as a filter that masks and a thread that handles;
     - the firmware's watchdog ping every 12 s;
     - per-file VMs with their own address-space slots and kernel ranges, binds through the 04
       §4.4 lock, flush, unlock sequence;
     - groups made resident on a free group slot until destroyed (no time-slicing yet: `EBUSY`
       when all eight are taken);
     - each queue's sync object as the job's fence;
     - tiler heaps and their out-of-memory growth (08);
     - files' cleanup deferred to the driver's thread.

   The MCU boots on the render node's first request, not at attach.

   What the board taught:
   - **A fault is stopped before the core lock is taken.** The first fault test wedged the board.
     The MMU interrupt thread waited for the core lock, which a request held while it waited for
     the firmware, which the fault had stopped. The thread now disables the faulting slot first
     (04 §4.9.1). The bookkeeping follows under the lock: the VM is marked faulted and enabled
     again before its next use, and every queue of its groups is marked fatal.
   - **A failed job still completes.** A queue made fatal has its sync object written to its
     last job's number with an error status, as group destruction does. A waiter on a dead
     context returns instead of waiting forever.
   - **Memory is never freed while still mapped for the GPU.** These are retired with their VM
     instead:
     - a mapping only partly replaced by a bind;
     - a destroyed VM's heaps;
     - buffers already made when a group or heap creation fails.

     `mem::update` unlocks even when the flush fails. A cache-flush completion already latched
     (a stream's own `FLUSH_CACHE2` raises it too) is cleared rather than refused.
5. The render node's ioctls, then Mesa from the 15.1 packages. **Met for panfrost (GLES) through a
   test harness; not met on stock packages, and not met for panvk:**
   - **The ioctls.** All of panthor's 1.6 interface (`uapi.rs`, from Collabora's MIT header): device
     queries, VMs and binds, buffers and their mmap offsets, groups, submits with sync operations,
     group state, tiler heaps, and the flush-ID page at the user-MMIO offset. The flush-ID page
     comes through `sys/drm`'s `mmap_special` hook.
   - **panvk is not in the packages.** Mesa 26.2.2 on the board has `panthor_dri.so`,
     `panfrost_dri.so` and `komeda_dri.so`, but no panvk Vulkan driver (only lavapipe and radv).
     The planned exit, panvk's vkcube and Sway on Vulkan, is out of reach without building Mesa.
     The sibling project reached the same conclusion (`../AbyssBSD/docs/boards/orangepi-6-plus/gpu.md`).
   - **Stock libdrm cannot find a GPU that is not on PCI.** FreeBSD's libdrm 2.4.134 parses only a
     `pci:` bus ID (`get_sysctl_pci_bus_info`). For any other device, `drmGetDevice2` fails, Mesa's
     loader prints `failed to retrieve device information`, and EGL does not initialise on the
     render node. Through komeda's card, Mesa falls back to llvmpipe. The kernel now publishes the
     sysctls FreeBSD's drm-kmod does, and they are not enough for stock libdrm:
     - `hw.dri.<unit>.busid` (`platform:panthor`, `platform:komeda`) and
       `hw.dri.<unit>.modesetting`;
     - per node, `dev.drm.<minor>.busid`.

     So with stock packages, stock FreeBSD would not get hardware GL here either.
   - **The harness.** `tests/graphics/panthor/libdrm-platform/build.sh` builds libdrm 2.4.134 into
     `/root/harness/libdrm` on the board. It applies the platform-device patch from the user's
     libdrm branch `freebsd-missing-node` (MIT, as libdrm is). The patch reads
     `dev.drm.<minor>.busid`, treats `platform:` as a platform device, and pairs nodes by bus ID.
     Programs get it only through `LD_LIBRARY_PATH`; the system's libdrm is untouched. With it:
     - **GL works.** `gles_probe` on the render node and through komeda's card (Mesa's kmsro):
       `GL_RENDERER Mali-G720 MC10 (Panfrost)`, OpenGL ES 3.1, Mesa 26.2.2. The clear and a
       triangle read back right.
     - **The Sway capture works.** `run-sway-panthor.sh` produced
       `tests/graphics/accept-aarch64-panthor-sway.png`:
       - Sway 1.12, wlroots' `Creating GLES2 renderer` with `GL renderer: Mali-G720 MC10
         (Panfrost)`;
       - komeda's card scanning out LINEAR buffers;
       - fastfetch naming the GPU;
       - glmark2's jellyfish reporting the same renderer, at about 4,100 frames a second.

     That is evidence for the kernel, not the stock-package acceptance. The decision (user,
     2026-11-25): the patched libdrm is what development and testing use. The patch goes upstream
     later; until libdrm describes platform devices, AbyssBSD will likely carry its own libdrm,
     as a recorded deviation from the stock-package rule. Until then the stock exit stays
     recorded as not met.
   - **Offsets are global across cards.** The first Sway run drew the background right and every
     window as garbage, on screen and in the capture. kmsro imports komeda's scanout buffers into
     panthor's file, and a PRIME import keeps the exporter's mmap offset. With one offset space
     per card, an imported buffer's range overlapped panthor's own buffers. `by_offset` then found
     the wrong one: `mmap` failed with `EINVAL` or mapped another buffer. `sys/drm` now hands out
     offsets from one space for all cards (test `a_buffer_imported_from_another_card_maps_as_itself`).

   - **Finished timeline points are dropped at once.** The first Sway runs started at 95 frames
     a second and decayed to none. `tests/graphics/panthor/gl_frames.c` (frames with no display)
     showed each frame 0.2 ms slower per 100 frames. The cause was `sys/drm`'s timeline syncobjs:
     - they kept finished points until 4,096 had piled up;
     - a wait's fence was every point up to the one waited for;
     - so each submit's wait and each frame's fence wait checked, and registered a waker on,
       every earlier frame's fence.

     A timeline now drops its leading finished points at every new point, and a wait covers only
     the points not yet finished (test `a_timeline_waits_only_for_what_has_not_finished`).
     `gl_frames` is now flat over 3,000 frames: 0.067 ms each, and 0.23 ms with a texture
     uploaded each frame. Under Sway, the jellyfish holds 4,030 to 4,160 frames a second
     (0.24 ms) over 90 s, as the capture shows. The sibling project's port of Linux's driver
     reached about 711 (2,600 pinned to the big cores).
   - **Against FreeBSD on the same board (2026-11-26).** `tests/graphics/panthor/compare.sh` ran
     the same measurement on each system, as root with nothing else on the display:
     - `gl_frames`;
     - Sway with two windows and glmark2's jellyfish at 800x600 for 30 s, unpinned and then on
       the big cores.

     The two setups:
     - **AbyssBSD:** the kernel of `92397f5`, through the harness libdrm.
     - **FreeBSD:** the board's FreeBSD 16-CURRENT running the sibling project's port of Linux 7.0's
       panthor (`panthor.ko`, with its frequency scaling), komeda and drm-kmod, and that project's
       patched libdrm 2.4.134.

     Both use Mesa 26.2.2.

     | | AbyssBSD | FreeBSD | ratio |
     |---|---|---|---|
     | jellyfish, unpinned | 5,155 frames/s (0.194 ms) | 2,544 (0.393 ms) | 0.49 |
     | jellyfish, big cores | 5,144 (0.194 ms) | 2,363 (0.423 ms) | 0.46 |
     | `gl_frames`, ms a frame | 0.070 | 0.284 | 0.25 |
     | `gl_frames` with an upload | 0.233 | 0.682 | 0.34 |

     The ratio is AbyssBSD's time over FreeBSD's, so lower is faster. AbyssBSD's GPU stays at the
     firmware's 900 MHz. FreeBSD's frequency scaling takes the GPU to 1,000 MHz under glmark2, but
     holds it at 72 to 216 MHz on work as light as `gl_frames`, so that row says less about the
     kernel. One run each; neither side was tuned.

   Open:
   - **Scheduling.** Groups stay resident until destroyed; with more than eight groups, creation
     fails with `EBUSY`. Time-slicing, priorities and suspend and resume (07) are owed.
   - **Not done:** halt, suspend and resume, recovery after a hang (07 §7.10), and the
     protected-mode paths.

## 18. Southern Islands on the Mac Pro 2013 (two FirePro D700)

The track is [MACPRO.md](MACPRO.md); this is its graphics half. The GPUs are Tahiti XT (Graphics Core Next 1.0,
`1002:6798`) at `2:0:0` (subsystem `106b:0128`, no outputs) and `6:0:0` (`106b:0127`, the monitor).
Code: `drivers/gpu/amd/amdgpu/src/si` (MIT, with AMD's notices); the kernel half goes in `drivers/gpu/drmn`.

### 18.1 Reference and licence

The reference is AMD's driver as the `../AbyssBSD` fork runs it: `../AbyssBSD/kmod/drm` at
`e90c912900` (branch `sysfbdrm`), under `drivers/gpu/drm/amd`. That is stock `drm-kmod` plus the
fork's four changes for this machine. It is read **directly** (owner, 2026-11-29): its files are
MIT. The Southern Islands plan in `~/Projects/OS/chinese-wall/specs/amd-southern-islands` still says
the dirty room reads them; the owner's decision replaces that for this track. Its list of sections,
and the Mac Pro thermal specification (sections 03 and 05 to 07), remain the best map. `drm/radeon`
is not the reference.

The licence of each file is still checked before it is read. A header probe of all of `amd/` on
2026-11-29 found 2,364 files of 2,375 MIT (by SPDX tag or the MIT permission text). The rest:

- `GPL-2.0 OR MIT`, used as MIT: `amdgpu_preempt_mgr.c`, `amdgpu_res_cursor.h`,
  `amdgpu_vm_pt.c`, `amdgpu_vm_tlb_fence.c`, `amdkfd/kfd_svm.h`.
- **Not read:** `amdgpu_vkms.h` (GPL-2.0+), and, with no licence in their headers,
  `amdgpu_vkms.c`, `amdgpu_freebsd.c`, `amdgpu_trace_freebsd.h`,
  `display/amdgpu_dm/amdgpu_dm_trace_freebsd.h`, `include/asic_reg/dcn/dcn_4_1_0_sh_mask.h`.

None of those is on the Southern Islands path. The probe covers only `amd/`: a file of the DRM core
or of the buffer manager (`ttm`) is checked on its own before it is opened. A file of ours derived from AMD's carries AMD's
copyright first, then the AbyssBSD Project's.

### 18.2 What differs from the RDNA2 driver (§16)

| | Raphael (§16) | Tahiti |
|---|---|---|
| Register window | BAR 5 | **BAR 2** (256 KiB); video memory in BAR 0 (256 MiB window) |
| Block discovery | IP discovery table | none: the PCI ID names the chip |
| Firmware loading | security processor | by the driver, block by block |
| Video BIOS | `atomfirmware` tables | legacy ATOM tables; one interpreter runs both |
| Display | DCN 3.1 and its microcontroller | DCE 6.0 |
| Power management | firmware's | the driver builds the GPU system management controller's state tables (`si_dpm`) |
| DMA | SDMA 5 | the two older DMA engines |

So Southern Islands is its own modules. The RDNA2 paths stay as they are.

### 18.3 What the fork changed, as requirements

| Fork commit (`kmod/drm`) | Requirement here | Where |
|---|---|---|
| `3aadfdfe05` (a) | Virtual voltage IDs are replaced only after every table that holds them is parsed | **S0, done:** only `PowerPlay::resolve` yields millivolts |
| `3aadfdfe05` (b) | No display-clock voltage floor | **S2b, done** (`si::policy`) |
| `6730343fad` | While the machine's power limit is on, each GPU holds its lowest state (the D700's BIOS has no thermal state: that is the 300 MHz battery state) | S2b, the decision, done; S2d feeds it from `asmc`'s `on_platform_limit` |
| `e90c912900` | A limit already on when power management starts is applied | S2b takes the limit as a state, not an edge; S2d: `on_platform_limit` reports it at registration |
| `b85c6d4327` | A video-decoder firmware that fails validation (the display GPU's does, every boot) leaves the device up without the decoder | S5 |

### 18.4 Stages

QEMU has no Tahiti, and AbyssBSD does not run on the Mac Pro yet ([MACPRO.md](MACPRO.md)), so
**each stage exits on host tests**: against register models and the machine's captures. What only the
machine can show is listed for its bring-up. Power management comes before any stage whose test on
the machine would load the GPUs: both share the CPU's one fan.

| Stage | Work | Exit (host) |
|---|---|---|
| **S0** | Identification; each GPU's own video BIOS from `VFCT`; leakage voltages through the BIOS's `SetVoltage` table; the `PowerPlay` states and clock-to-voltage tables | Both D700 ROMs parse to the measured levels and voltages |
| **S1** | The rest of the power data: voltage regulator objects, limits, leakage and phase-shedding rows, the fan table; firmware files (`tahiti_*`) and their headers; attach under `vgapci` with registers in BAR 2, writing nothing | The ROMs and the firmware files decode; a register model accepts the attach |
| **S2a** | Power management's transport: the GPU's system management controller: its memory, start and stop, firmware load, messages, firmware header | A model controller loaded with the real firmware |
| **S2b** | Its decisions: which power state, the adjustment rules, the §18.3 behaviours | The D700 ROMs plan what the machine's fixed kernel logged |
| **S2c** (done) | The tables the controller runs from: voltage, initial, ACPI and driver states, engine clock, memory registers and timings, power containment | The tables built for each D700, field by field against the reference's layouts and the fork's logs |
| **S2d** | The enable, switch and disable sequences; heat polling; `asmc`'s limit; the first machine run behind a trigger | Each sequence as an ordered trace against the model |
| **S3** | Display (display engine DCE 6.0): the firmware's picture adopted, then mode setting through AtomBIOS; the kernel mode setting card | A register model of the display controller and link sequences; the machine's connector table decoded |
| **S4** | Memory controller and its address remapping table, interrupt ring, graphics, compute and DMA rings, the render node for `radeonsi` | Register and ring models |
| **S5** | The video decoder (`UVD` 3.1) and encoder, if wanted | §18.3's last row |

### 18.5 S0 (2026-11-29)

- **`vfct_image` takes the bus.** It used to take the first block with the right IDs, device and
  function, whatever its bus. Both D700s are function `0:0` of device `6798`, so both would have
  had the first GPU's BIOS. Now a block on the function's own bus wins, and the first other one is
  the fallback. FreeBSD's `drm-kmod` requires the exact bus.
- **`si::voltage`.** `SetVoltage` (command table 67, content revision 3) is run for IDs `0xff01` to
  `0xff04`. The interpreter of §16 runs it unchanged. It reads one register (dword `0x5d`) to
  choose the die's bin.
- **`si::powerplay`.** Table format 6: states, levels, and the core and memory-interface
  clock-to-voltage tables, then `resolve`. Unlike the reference, an ID with no voltage refuses the
  table (the GPU then keeps its boot clocks) rather than staying in it as a voltage.
- **The real ROMs.** `AMDGPU_SI_VBIOS_DIR=<dir> cargo test -p amdgpu` runs
  `si::rom_tests` on `vbios-gpu0.rom` and `vbios-gpu1.rom` (the fork project's dumps in
  `../abyss-swift-vm`; not committed). macOS's own copies (`ATY,bin_image`, 2026-11-29) are
  byte-identical, GPU 0's at bus 2 and GPU 1's at bus 6. Each performance state reads 300/150 MHz,
  450/1370, then 650 and 850 at the virtual IDs. With a leakage register value of `0x29xx` they
  resolve to 893/1062 mV on GPU 0, and with `0x2cxx` to 881/1043 mV on GPU 1: the voltages the
  fork measured. (The machine's own values, read later, are in §18.10.) Those register values were first found by trying values. S1's leakage cross-check
  (below) shows the lookup agrees with the ROM's own tables; the register values themselves are
  still not read from the machine.
- The `ASIC_Init` table (command table 0) does not end with every register reading zero: it polls.
  It is only needed for a GPU the firmware did not post.

**Where the machine's BIOSes come from.** The Mac Pro has a `VFCT` table (`acpidump.dsl`: 131,232
bytes, room for two 64 KiB images), and the fork's logs show `drm-kmod`, which requires the exact
bus, fetching both GPUs' BIOSes from it. The corpus has not the table itself, and macOS 12.7.6
does not publish its ACPI tables.

### 18.6 S1 (2026-11-29)

- **Power data.** `si::powerplay` now also reads the limits (129 W, containment from 87 W, 20 %
  overdrive), the four leakage voltage rows, the one phase-shedding limit, the fan table and the
  platform's voltage timings. `resolve` also gives the boot state the clocks and voltages of
  `FirmwareInfo` (`si::firmware_info`: 450 and 150 MHz, 881 mV), which S0 had missed. A table that
  asks for what the D700 has not (voltages found at run time, battery clock limits) is refused.
  The extended header names only the video encoder's table (S5).
- **Voltage control** (`si::voltage_objects`): the core, memory and memory-interface voltages are
  all set through pins; the core's table has 16 steps from 800 to 1156 mV. No phase-shedding pin
  table, no serial regulator interface.
- **Leakage cross-check.** The ROM's leakage objects (modes `0x10` and `0x11`) list five bins, a
  voltage and the highest leakage value of each. With the register's bits 4 to 13 set to either
  end of each bin, the `SetVoltage` table answers that bin's voltage: `0xff01` from mode `0x11`
  (918 down to 862 mV), `0xff02` from mode `0x10` (1100 down to 1025 mV). So GPU 0's leakage value
  is in 650 to 696 and GPU 1's in 697 to 736, if the fork's voltages are right.
- **Firmware** (`si::firmware`): the files `drm-kmod` loaded on the machine are
  `tahiti_{pfp,me,ce,rlc,mc,smc}.bin` (and `uvd`, S5). The memory controller's has 36 register
  settings before its image; the management controller's image loads at `0x10000` and is checked to
  end inside its 128 KiB. `AMDGPU_SI_FIRMWARE_DIR=<dir>` tests the real files (the fork's
  `firmware/amdgpukmsfw-files`). The containers' CRC field is not a CRC-32 of the image, and the
  reference does not check it.
- **Attach.** `vgapci` maps a Southern Islands GPU's BAR 2 and nothing else: no video memory, DMA,
  interrupt or bus mastering. `drmn` takes it before the RDNA2 path, reads the memory size (all
  ones: no answer; zero: not initialised by firmware) and the leakage register, and decodes its
  BIOS from `VFCT` without running a table. It writes no register. `gop-kms` keeps the display.
  The first boot on the machine will therefore log each GPU's leakage value. Tested by a register
  model (`amdgpu::si`); the `vgapci` and `drmn` glue has no model and has not run on the GPUs.

### 18.7 What macOS shows (2026-11-29)

`tests/corpus/macpro61/macos/gpu-tree.txt`:

- **Bus 2** (`106b:0128`, `ATY,Ikura`) has one framebuffer, port 0, connector type `0x800`, no
  display.
- **Bus 6** (`106b:0127`, `ATY,IkuraS`) has six, ports 0 to 5, connector type `0x400`. The boot
  display is port 5, which the firmware calls `DP6`, at a 241.5 MHz pixel clock.
- Reading `0x400` as DisplayPort and `0x800` as HDMI (macOS's connector type codes; to be checked
  against the ROM's connector table in S3), the HDMI port is wired to the GPU at bus 2, which the
  FreeBSD capture saw with nothing connected, and the six Thunderbolt ports to the one at bus 6.

macOS also gives the memory: vendor ID 6, revision 6 (as its driver numbers them), 150 MHz at
boot and 1370 MHz at most; the engine 450 MHz at boot and 850 MHz at most; a 27 MHz reference
clock. The values are kept with the captured ROMs, outside the repository
(`../AbyssBSD-Rust-notes/macpro-capture-2026-11-29/`).

**For the machine's bring-up:** the first AbyssBSD (or FreeBSD) boot: each GPU's leakage value from
`drmn`'s log, and `VFCT` itself, to check each block equals its ROM.

### 18.8 S2a and S2b (2026-11-29)

**S2a, `si::smc`.** The controller's memory is reached through an index and data register pair,
which only `Controller` touches (what changes it takes `&mut self`, in place of the reference's
lock). It has bounded word access and copies (big-endian, a partial last word keeping what
follows), reset, clock, the jump at address 0, firmware load, messages with a 100 ms wait, halt
(which says whether the controller stopped, and is no error if not),
resume, the level forcing messages, and the firmware header at `0x10000`. The header is inside the
loaded image, so the model, loaded with the real `tahiti_smc.bin`, gives the real table
addresses (the state table at `0x1ecf8`, and so on; a test pins all nine). Differences from the
reference: an access must lie wholly in the controller's 128 KiB, and the header's addresses are
checked. The type does not yet make one GPU have one `Controller` (it borrows the register
window): S2d gives each GPU's one owner a sleepable lock, since a message can spin for 100 ms.

**S2b, `si::policy`.** `plan(table, voltage steps, displays, heat)` is a pure function. Cool, it
runs the performance state; hot (the machine's limit, or the GPU's own temperature) it asks for the
thermal state, which on the D700 falls through to the 300 MHz battery state, lowest level only.
Then the reference's adjustment rules, **without the display-clock voltage floor**. On both real
ROMs, with no display, it gives exactly the levels the fork's fixed kernel logged on the machine
(`amdgpu-nodisp.log`): 825, 881, 893 (GPU 1: 881) and 1062 (1043) mV. Other differences: no
battery-power rules, no video clocks, and displays whose state is unknown keep the memory clock
fixed.

**What S2b does not yet decide from.** The displays' state. `Unknown` costs heat on the GPU with
the monitor: its memory stays at 1370 MHz, and its lowest level rises to 342.5 MHz at 880 mV,
where the fork's machine idled at 300 MHz and 825 mV. So S2d probes which display controllers are
scanning out and their vertical blank, reads only, rather than waiting for S3; `Off` is only for a
GPU known to have no display. And the GPU's temperature must be polled: the reference takes an
interrupt, and `vgapci` gives these GPUs none (S4).

**For S2c.** Run on both ROMs, the clock tables `ComputeMemoryEnginePLL` (60) and
`ComputeMemoryClockParam` (70) only calculate (no register is read or written). Given what the
reference gives it (the engine clock with flag 2, then the memory clock),
`DynamicMemorySettings` (63) reads `BIOS_SCRATCH_4` and reads and writes the memory arbiter's
registers `0x9dd`, `0x9de` and `0xa02`. The interpreter runs all three unchanged. S2c also needs
what the reference reads from the running GPU and nobody has captured: the clock registers' boot
values, the PCI Express link speed, the memory controller's timing registers and the memory module
index (`BIOS_SCRATCH_4`). `drmn`'s read-only attach should log them on the first boot.

### 18.9 S2c, first two parts (2026-11-29)

**`si::tables`.** The layouts are `sislands_smc.h`'s, packed and big-endian; the offsets are the C
compiler's, printed from that header (a level is 148 bytes, the state table 3012). To print them
again: a C file that defines `u8` and `u32` (from `stdint.h`), includes `stdbool.h` and then
`sislands_smc.h`, and prints `sizeof` and `offsetof` of its structures, compiled with
`gcc -w -I <kmod/drm>/drivers/gpu/drm/amd/pm/legacy-dpm`.

- **Voltages.** All three are set through pins. A level's voltage is written as the first step at
  or above it; the state table holds the three tables' pin values row by row, their masks, and the
  step of the highest core voltage in the video BIOS. The memory's voltage is its low step up to a
  300 MHz memory clock.
- **Standard voltages.** What the controller's power estimate assumes: the leakage table's row that
  goes with the core-voltage table's row of the same voltage (the platform bit says so). A voltage
  with no row of its own takes the next row up, which is why 825 mV reads 881 and, on GPU 0, 881 mV
  reads 863 (its row says 880). Kept as the reference has it: the fork's measurements are of this.
- **Power limits:** 129,000, 87,000 and (80 % of near) 69,000 mW. Raising the limit (overdrive) is
  left out, as are phase shedding, serial regulators and the platform power manager.
- **Containment:** each level's most clock pulses skipped and its power ratio to the level below.

**Checked against the machine.** From each real ROM through `policy::plan` to these, the results
are the fork's log of its fixed kernel: the 16 core steps with their pins and mask `0x4020b881`,
the standard voltages 881, 863, 863 and 1025 mV, most skips 0, 85, 80 and 62, ratios 992, 1034 and
1458, and the three limits.

**Left in S2c:** the engine clock (its dividers, the 256-entry table), the memory clock, the memory
timings and register table, the initial and ACPI states, the system flags, the leakage, thermal
estimation and ramping tables, and the assembly of the state table. The first four need the
running GPU's registers (§18.8).

The remaining tables have no line in the machine's log, so tests of them written from this
project's own reading of the reference would only repeat that reading. Two better oracles: a
trace from the machine (the fork's module printing every copy to the controller and every message,
which gives every table byte for byte and S2d's order; it needs a boot of the fork's FreeBSD), or
the reference's pure functions compiled on the host against given inputs.

### 18.10 The machine's trace (2026-11-29)

The fork's session booted the Mac Pro from a FreeBSD stick and loaded its `amdgpu`
(`e90c912900`) with a logging patch of this project's: every register access of `si_dpm.c` and
`si_smc.c` for both GPUs, with a read-only snapshot before power management started (22,769
lines, none missing), and the machine's ACPI tables with `VFCT`. It is kept outside the
repository (`../AbyssBSD-Rust-notes/macpro-capture-2026-11-29/`), since its bytes come from the
video BIOSes; `si::capture_tests` reads it when `AMDGPU_SI_CAPTURE_DIR` names its `freebsd/`
directory. Only those two files are traced: what AtomBIOS tables write themselves is not in it,
nor anything of the power limit, thermal or disable paths. No load was run.

**It confirms:**

- `VFCT` gives each bus the same bytes as that GPU's ROM dump.
- **The leakage registers** read `0x2ad2` (value 685, bus 2) and `0x2d12` (721, bus 6). They give
  893/1062 and 881/1043 mV: the voltages the fork measured, now from the machine's own value.
  The ROM tests use these; the earlier values found by trial are gone.
- Both GPUs read 6144 MiB (initialised by firmware), and memory module index 2.
- **The state table** at the address the firmware names: the pin rows (the first
  `0x312000`), masks, highest-voltage step (11 and 10) and the three power limits are byte for
  byte what `si::tables` writes.
- **The first state switch** on both GPUs: the level count, each level's clocks, four voltages and
  containment bytes are byte for byte what `si::policy` and `si::tables` give. On bus 6 that is
  with its monitor taken into account: its sixth display controller was on, 2720 by 1481 with 41
  blank lines, 461 µs at macOS's 241.5 MHz, so the memory clock could change. With the displays
  unknown the test would not pass. **S2d's probe of the displays needs the pixel clock** as well
  as the controllers' totals.
- A halt stops the controller's executing at once, all ten times.

**It adds, for S2c and S2d:**

- State table bytes 0 to 3 are `00 55 0b 02` (`0a` on bus 6): internal thermal protection; system
  flags `0x55` (battery-power pin, `GDDR5`, regulator-hot, regulator-hot on a configurable pin);
  the highest-voltage step; extra flags `0x02`.
- The regulator-hot pin is 6, from the `PowerPlay` field that otherwise is a back-bias time.
- The ultra-low-voltage state is a copy of the initial state, not zeros. The ACPI state's level has
  800 mV and no clocks.
- The enable halts, uploads and resumes once more and sends `StartFanControl` before it ends:
  probably the fan table, which this project has not planned. To settle in S2d.
- The display messages are `NoDisplay` on bus 2 and `HasDisplay` on bus 6, repeated.
- Bus 2 was also switched to a three-level 650 MHz state and back, probably for its video decoder
  (bus 6's failed to start, as always).

### 18.11 S2c: the clocks (2026-11-29)

**`si::clocks`.** The engine clock's loop words from `ComputeMemoryEnginePLL` and the memory
clock's from `ComputeMemoryClockParam` (both only calculate: the code refuses a divider table that
touches hardware), each starting from the clock registers as they were before power management;
spread spectrum from `ASIC_InternalSS_Info` (format 3; both clocks are spread on the D700, so the
Mac Pro thermal specification's "run without spread spectrum" does not apply here); the memory's
strobe mode, flags and delay-locked loops; and the 256-entry engine clock table.

**Checked against the trace:** the clock words, strobe byte and memory flags of every level of the
first state switch, and all 2048 bytes of the engine clock table, on both GPUs. Two deliberately
broken builds failed those tests.

### 18.12 S2c: whole levels and the state table (2026-11-29)

**`si::state`** lays out whole levels (activity thresholds and timers, clocks, voltages,
throttling, containment) and builds the **initial state table** (flags, voltages, limits, the
initial, ACPI and ultra-low-voltage states and the initial one again as the driver state) and each
**driver state** a switch uploads, with the display watermark threshold and the regulator-hot pin
that go in soft registers.

**Checked against the trace, on both GPUs:** all 3012 bytes of the state table as it stands when
power management has started, every byte of the first driver state switched to (four levels), and
both soft registers. Before the activity thresholds' formula was corrected (a missing factor of
100), the driver state's test failed at the first level.

**What the tests are given, not read:** the activity timers' clock (the clock pins are read by
code the trace does not cover; the machine's own timer words say the 27 MHz reference is used
as is) and the PCI Express speed (8 GT/s, as the capture's `pciconf` shows; `drmn` must read it
on the machine). The registers come from the trace's first reads.

**Left in S2c:** the memory arbitration timing table and memory register table (table 63 and the
video BIOS's memory register data), and the controller's power estimation tables (leakage, thermal
estimation, throttling configuration). With S2d, the switch sequence and the fan table question.

### 18.13 S2c: the memory arbitration timing sets (2026-11-29)

**`si::arbitration`.** A set is the memory controller's two timing registers, a refresh rate and a
burst time. The video BIOS's `DynamicMemorySettings` table **programs the live timing registers**
for a level's clocks, and the driver reads them back: building a set writes hardware. So the
arbiter first moves to its second set of registers (`switch_to_second_registers`), as the
reference does before any set. S2d must keep that order.

**Checked against the trace, on both GPUs:** the switch is the machine's five register writes; and
with the registers seeded as the GPU was and changed by the trace's writes, running the table for
the boot level (set 0) and the first switch's four levels (sets 3 to 6) gives every read-back the
machine saw and the bytes it uploaded. This tests `atom.rs` on a table that does real register
work.

**Left in S2c:** the memory register table (the video BIOS's per-clock memory settings, which each
level's register slot names), the thermal estimation table, the throttling configuration and the
1,024-byte leakage lookup. `si::state` still refuses a driver state until the caller declares the
memory tables in place.

### 18.14 S2c: the memory register table (2026-11-29)

**`si::memory_registers`.** From `VRAM_Info` 2.1, for the memory module `BIOS_SCRATCH_4` names
(2 on both GPUs): each listed register and its value per memory clock range, each paired with the
register the controller writes through while the memory runs slowly, plus the mode command
registers (upper halves from the live GPU) that `MC_SEQ_MISC1` and `MC_SEQ_RESERVE_M` bring along.
Only columns that differ between ranges are sent.

**Checked against the trace, on both GPUs:** the 14 copies to the shadow registers are the
machine's writes in order; the whole 1,348-byte table, the sequence-index soft register, and the
first switch's four sets match byte for byte.

**Left in S2c:** the thermal estimation table, the throttling configuration and the 1,024-byte
leakage lookup.

### 18.15 S2c finished: the estimation tables (2026-11-29)

**`si::estimation`** (and `si::fixed`, the 32.32 arithmetic of `drm_fixed.h`, MIT, ported with its
rounding and operand shifting): the thermal estimation filter's constants for Tahiti XT, and the
power estimate's configuration with the 16 by 32 leakage lookup, computed from the video BIOS's
leakage current and leakage voltage rows. The averaging window register is set first, as the
reference does, and its length read back.

**Checked against the trace, on both GPUs:** all 204 bytes of the thermal table, all 1,064 bytes of
the configuration table with its 512 leakage values (so the arithmetic is bit for bit), the window
register write and the ticks-per-microsecond soft register. Changing one leakage coefficient fails
the test.

**So every table the controller is given at power management's start and first switch is built and
matches the machine** (state table, engine clock table, memory timing sets, memory register table,
thermal and power estimate tables, soft registers named above). The fan table, if the extra upload
at the end of the enable is one (§18.10), is S2d's question.

**S2d** is the order everything happens in: the register programming around the tables (voltage
control, spread spectrum, thermal protection, timing and deep-sleep registers, the hardware
activity-counter configuration, whose constant lists are not yet ported), the controller's start,
the messages, the switch sequence, the read-only probe of the displays (with the pixel clock),
heat polling and `asmc`'s power limit. The trace holds every one of those writes and messages in
order.

**How S2d is to be built and tested.**

- One sequence, in `drivers/gpu/amd/amdgpu/src/si` over one hardware trait, so `drmn` and the test run the same
  code. Every step that can fail without the hardware runs before the first write. The controller's
  stopped, running and halted states become types; uploads and timing sets only when it is not
  running.
- The test replays the trace in lockstep: each access the driver makes must be the trace's next
  line (reads are served its values, writes must equal them). The exceptions are listed: the
  muted firmware words; the video BIOS tables' own accesses, run against a register map with the
  read-backs checked; and reads made by files the trace did not cover.
- **A matching replay is not proof of safety on AbyssBSD.** The trace starts from the state the
  fork's driver left after its other blocks started (only the two power management files were
  traced). So `drmn`'s read-only attach logs every register S2 reads, and on the first AbyssBSD
  boot that log is compared with the trace's first lines before the hardware path is ever
  triggered. The interrupt controller's enable is logged too: the enable unmasks thermal alerts,
  and these GPUs have no interrupt vector (S4), so heat is polled.
- **The power limit and shutdown paths have nothing from the machine.** Without a second capture
  (the fork's forced-level control toggled with logging on, and a reboot with its log streamed
  off the machine; neither needs a load), they are tested against the model only and marked
  unverified.
- The display probe needs the pixel clock, which the display controllers' registers do not hold:
  to settle, with the method's error stated, since the monitor's blank is 11 µs over the limit.

### 18.16 S2d: starting and switching, replayed (2026-11-29)

**`si::dpm`** is the sequence: `set_up`; `Design::prepare` (everything that can fail without the
hardware); `enable` (voltage control, the memory register table, timers and gaps, the controller's
firmware, every table, the counters, the delays, the controller's start, throttling and the thermal
controller with the GPU's fan table); `tell_displays`; `switch` to a planned state; `allow` its
levels; `renew_thermal_range`. `si::activity`, the counter configuration, is generated from the
reference.

**Checked in lockstep (`si::replay_tests`), both GPUs, to the end of the trace:** every register
access is the machine's next one; reads are served what the machine read, writes must match. That
covers the start, the first switch, the level setting, the one renewal of the thermal range, every
display update, and on bus 2 two later switches with the activity accounting already on. The first
of those is to the video decoder's state (see 18.19). Not checked:

- the reference's probe of the memory before power management (each GPU's first five lines). It
  includes one write, of `MC_SEQ_IO_DEBUG_INDEX`, which this driver does not make;
- the logging patch's snapshot; the muted firmware words (compared with the file instead); each
  GPU's last read, whose repeat count the logger never wrote; two reads by another thread's sensor
  query (`0x1e6` and `0x1c5`, read nowhere else);
- the video BIOS timing table's own accesses. They run on a register file whose read-backs are
  checked. The running controller also changes the burst time (`0xa02`), so the file is reseeded
  before the later switch.

The test is also told the chip revision, the two clock pin registers behind the timer clock (not
logged; read as 0) and the displays at each step. For bus 6's monitor it is told controller 0. The
second boot's switch with the monitor on writes that index to the controller (18.20).

**Branches the machine never took (`si::dpm_tests`, against the controller model):** the first
revision's sleep divider, a fan with no maximum duty, the wrong memory module, a controller already
running, moving the slow clock off a dark controller, and refused messages. As in the reference, a
refused display notice or disable passes, and a refused long-term average is given up. A refused
enable stops the switch. No test covers a board without engine spread spectrum or without a
regulator-hot pin.

**With displays on,** a switch also tells the controller the first one's index (18.20).

**What the replay showed that the table tests did not:** the state table goes up with its power
limits zero, which follow on their own; the controller's header words are read in another order;
a halt first checks the controller runs; the memory's sequencer and stutter registers are read
only for the levels that need them.

**Left in S2d:** shutdown (disable), heat (the platform limit and the GPU's temperature) and the
second capture of both, the display probe and its pixel clock, and `drmn`: the read-only log to
compare first, the trigger, and the sleepable lock that gives each GPU's controller one owner.
Nothing has run on a GPU.

### 18.17 S2d: the read-only survey (2026-11-29)

At attach, on a GPU the firmware initialised, `drmn` now logs the registers power management starts
from (`si::survey`), as `si survey <bus>: <register>=<value> ...` lines, then the revision, the
memory module and the memory type it reads from them. It writes nothing. A test checks that the
survey covers every register the reference read before its power management started, except
`MC_SEQ_IO_DEBUG_DATA`. That one, like the PCI Express port register, needs an index written first.
The survey also reads three registers the trace did not log: the timer clock's two pin registers
and the revision strap.

**On the first boot, from power off** (18.25), save the kernel messages to a file and compare,
before any run. (The comparison takes each GPU's first survey and golden preview in the file,
attach's, so what a later run logs does not disturb it.)

```sh
AMDGPU_SI_CAPTURE_DIR=<capture>/freebsd AMDGPU_SI_SURVEY_LOG=<messages> \
    cargo test -p amdgpu a_logged_survey -- --nocapture
```

It fails with every register that differs from the reference's first read, and prints those the
trace never read. A difference is not necessarily a fault. The reference read after its own driver
had set up the GPU's other blocks (memory controller, display), and AbyssBSD leaves them as the
firmware did. Each one has to be explained before the trigger is used. The comparison has run only
on logs made from the trace, one matching and one with a register changed.

### 18.18 S2d: the second boot, and a fan correction (2026-11-29)

A second cold boot's trace (`<capture>/freebsd2`) replays on both GPUs through its load, with the
same sequence of steps. It needed one more exception: one message's
second read of the answer is missing where the sensor thread's reads interrupted it (a logger race,
inferred). The VFCT comparison needs the first capture's `acpi/` directory.

**Corrected:** with a maximum fan duty of zero, the reference loads no fan table, sends no
`StartFanControl` and leaves the fan's mode alone. It also ignores a refusal of that message. The
first version started fan control regardless, and its test asserted that.

The shutdown path was not captured, so disable can only be tested against the model. The
platform-limit toggle is replayed (18.20).

**Before the trigger,** besides what 18.16 leaves:

- list from the reference's source what its other blocks do before its power management starts
  (golden registers, the memory controller's microcode, the interrupt controller's thermal
  enable), and do each one or say why not. The survey cannot show these: it reads only what power
  management reads.

### 18.19 S2d: the skipped switch (2026-11-29)

The switch the replay skipped, bus 2's second, is to the **video decoder's state**. This was the
video BIOS's state 2, of class `0x400` (`ATOM_PPLIB_CLASSIFICATION_UVDSTATE`). A state with video
clocks switches neither the engine's nor the memory's clock between levels, so the reference runs all
its levels as the top one: three at 650 MHz and 1370 MHz, 893 mV. With those levels the whole switch
and its level setting replay on both boots; with the state's levels unadjusted, the replay fails
inside it. The replay makes the levels itself. Planning for video, and the decoder's own clocks
(which the logging patch did not trace), are S5.

### 18.20 S2d: the power limit, and a switch with the monitor on (2026-11-29)

The second boot's longer trace replays to its end on both GPUs: the load, then the Mac's platform
power limit put on and taken off. Each is a display update and a switch. With the limit on, the plan
is the battery state with only its lowest level allowed, as the fork's change asks (this BIOS has
no thermal state). With it off, all four levels are allowed again. On bus 6 both switches have the
monitor on (its blank 461 µs, long enough to change the memory clock in).

**A reference bug, followed as it behaves.** With a display on, `si_upload_smc_data` means to give
the controller the first display's index and two watermarks. It writes the index, then compares
`si_write_smc_soft_register`'s result with `PPSMC_Result_OK` (1). The helper returns 0 for success,
so it returns early, and the watermarks are never written. The trace shows only the index write,
and the driver writes only the index. So a switch with displays on needs no watermarks from a
display driver, and the refusal 18.16 described is gone. Without the index write, the replay fails
at it.

What reads the limit (`asmc`'s `platform_limit`) and calls this is still to be wired.

### 18.21 S2d: when to switch (2026-11-29)

There is **one call for each thing that can change:** `Design::displays_changed`,
`platform_limit_changed` and `gpu_heat_changed`. The library keeps the last displays and heat, as
the reference keeps `thermal_active`, so a change of displays during a power limit does not lift
the limit, and neither source of heat clears the other. (The first version took both at once,
`update(heads, heat)`, which left each caller to remember the other's.) `switch`, `allow` and
`tell_displays` are not public, so `drmn` cannot call them. On each change, as the reference does
(`amdgpu_dpm_change_power_state_locked`), the library:

1. plans the levels (first, so that a plan that cannot be made sends nothing);
2. always tells the controller of the displays;
3. compares the planned levels (clocks, voltages, link speed) with the running ones
   (`si_check_state_equal`). If they are equal it sends nothing more, not even the level setting;
4. else switches, then allows all the levels, or only the lowest when hot.

The first update after `enable` always switches. Two differences from the reference: after a failed
switch or level setting the running levels count as unknown, so the next update tries again (the
reference takes the new state to be running); and the video clocks are not compared, since nothing
here plans a video state before S5.

**`Heads`** is now the controllers that are on, a bit each, and the first one's blank. The count
comes from the bits, so the two cannot disagree. A controller belongs in it only with a mode set,
which gives it a blank and gives the reference a line time. That settles the reference's other early
return in `si_upload_smc_data` (a line time of 0).

**The replay now checks the decision.** It says only what changed, and every switch made or left out
in both captures is the library's: 43, 8 and 131 updates on the two GPUs that must not switch, and
the switches at the start, after the video state, and on each change of the power limit. The video
state itself is still applied by the test. With every update switching, the replay fails. A
comparison of only the level count passes the replay, because every change of state in the captures
also changes the count; `si::dpm_tests` catches it (a short blank keeps four levels and changes
them).

**For `drmn`,** in the reference's order: after `enable`, say the displays, which makes the first
switch; then a power limit that is already on, as the fork applies it when its hardware
initialisation ends (`si_dpm_hw_init`); then call `renew_thermal_range` once (`si_dpm_late_init`).
A limit said first would make the first switch go from the boot state straight to the limited one,
which neither capture does. (An earlier version of this note had that order.)

**Open, before any run on the GPU with the monitor:** `Heads` cannot say that the displays are
unknown, so the policy's `Displays::Unknown` is not reachable from these calls. Until the display
probe exists, `drmn` cannot describe the firmware's picture on bus 6, and saying "none" would let
the memory clock change under it. Either the probe comes first or the calls take an explicit
unknown. Bus 2, with no display, does not depend on it.

### 18.22 S2d: what the reference sets up before power management starts (2026-11-29)

From the source (`e90c912900`; `amdgpu_device.c`, `si.c`, `gmc_v6_0.c`, `si_ih.c`, `gfx_v6_0.c`,
`si_dma.c`, `si_dpm.c`, all MIT). Tahiti's blocks are, in order: common, memory controller,
interrupt handler, graphics, DMA, power management, display, video. `amdgpu_device_ip_init` first
runs every block's software setup, with the common and memory controller blocks' hardware setup
inside that loop. Then come the interrupt handler's hardware setup, a firmware step that does
nothing here (power management has no `load_firmware`), and the rest in list order. So before
`si_dpm_hw_init` the reference has run what is below. The logging patch traced only power
management, so none of it is in the trace.

| Step | What it does | Decision |
|---|---|---|
| Device setup | `asic_init` only if the memory size reads 0; no reset (`si_need_reset_on_init` is false) | **Skip**, as the reference does on the Mac. An unposted GPU is already refused. |
| Before the blocks: `amdgpu_atombios_scratch_regs_init` | writes `BIOS_SCRATCH_2` and `6`: backlight and display switching flags for the video BIOS | **Skip.** The BIOS tables run here read neither (the lockstep's register file for the timing table holds `0x5cd`, `0x9dd`, `0x9de` and `0xa02` only, and the leakage table reads only its register). Before the third capture's window. |
| Common: revision | read from `CC_DRM_ID_STRAPS` | **Do:** `drmn` gives `Design` the surveyed revision. |
| Common: `si_fix_pci_max_read_req_size` | PCIe read request size | **Skip:** DMA only; bus mastering stays off. |
| Common: golden registers | four tables, 170 register patches (36 general, 7 run list, 126 clock gating, 1 more) | **Done:** `si::golden` (18.23). |
| Common: `si_pcie_gen3_enable` | retrains the link; returns early at 8 GT/s | **Skip, and require 8 GT/s.** On the Mac it touched no register (18.24). |
| Common: `si_program_aspm` | PCIe link power saving, with some clock settings | **Skip.** On the Mac it touched no register (18.24). |
| Memory controller: `mc_program`, `gart_enable` | CPU and GPU address maps, VGA, translation tables | **Skip** until S4. |
| Memory controller: `mc_load_microcode` | loads its engine's firmware and waits for memory training, only if the engine is not running | **Done:** `si::memory_engine` (18.25). |
| Power management's software setup | `si_dpm_init`: the trace's lines 1 to 5, a check that matters only to device `0x6819`; the link's speed | **Skip** the check. The speed comes from the PCIe capability's link status, a plain read. |
| Interrupt handler | interrupt ring, bus mastering, interrupts on | **Skip:** heat is polled (S4 adds interrupts). With bus mastering off the GPU cannot write a ring. `EnableThermalInterrupt` is still sent, as traced. |
| Graphics: `constants_init`, command processor | tiling and shader setup, rings | **Skip** until S4. |
| Graphics: run list controller (`rlc.resume`) | stops and resets it, writes two GPU memory addresses, loads `tahiti_rlc.bin`, starts it | **Skip** until S4 (see below). |
| DMA | its rings | **Skip** until S4. |
| `si_dpm_setup_asic` | clock registers, `STATIC_PM_EN` (trace lines 6 to 22) | **Done:** `dpm::set_up`. |

After `si_dpm_hw_init` come the display and video blocks and each block's late setup, including
power management's own `renew_thermal_range`, which is done. None of the rest comes first.

**Evidence for the skips** is the third capture's, in 18.24. (A first version compared the setup
functions' register names with the power management trace, which could not see computed addresses
or indirect spaces.)

**The run list controller is not needed to start (corrected).** An earlier version of this section
tied it to the golden tables and required porting it. That was wrong. It rested on the MIT `radeon`
driver's comment "DPM requires the RLC" (`radeon_pm.c`), which only checks that the controller's
firmware file is there. The order `radeon` runs in says otherwise. `si_init` writes the golden
registers, then calls `radeon_pm_init`, which for dynamic power management runs `si_dpm_setup_asic`
and enables it there and then (`radeon_pm_init_dpm`). Only afterwards does `si_startup` load the run
list controller. Neither `radeon`'s Southern Islands power management nor amdgpu's `si_dpm.c` uses
the controller. (`r600_dpm.c` has a function that asks it something; the Southern Islands code does
not call it.) So `radeon` starts power management on these chips with the golden values set and the
controller as the firmware left it. amdgpu's order, with the controller already running, is the one
the captures come from. So this driver follows `radeon` on this point, and loading the controller
waits for S4, with the GPU memory its two buffers need. `radeon` also loads the memory
controller's firmware inside `si_dpm_setup_asic`, which keeps the memory engine's check below.

**The link** and **the memory engine** are settled by the third capture (18.24): the firmware
leaves the link at 8 GT/s and the engine stopped.

**What the survey now shows** (read-only, added for this): the memory engine and its training
(`0xa32`, `0xa3a`), the run list controller (`0x30c0`), the interrupt ring (`0xf80`),
`MISC_CLK_CNTL`, `CB_CGTT_SCLK_CTRL` (`0x100` if the firmware already applied that clock gating
value; one register of 126, so not proof of the table) and the link's speed. The reference read the
first four as part of the steps above, and none has been read on the Mac under AbyssBSD.

**So the trigger needs** (as 18.24 settles it): read-only checks first (the link at 8 GT/s, the
interrupt ring off, no all-ones reads); then the golden settings; then the memory engine's firmware
loaded, and the engine required to run with its training done; then `set_up`.

### 18.23 S2d: the golden settings (2026-11-29)

`si::golden` writes Tahiti's four tables in the reference's order
(`si_init_golden_registers`). `si::golden_tables` is generated from `si.c`. An entry that clears
every bit writes the register without reading it. Any other entry reads, clears its bits and sets
its value, **unmasked**, as the reference does for chips of this age: two entries of the general
table set bits they do not clear. `apply` is to be called before `dpm::set_up`. Nothing calls it
yet.

**Checked:**

- the names resolve as `radeon`'s copy of the tables gives them in raw addresses. The 126 clock
  gating entries and the one-entry table are identical to `radeon`'s, in order. In the other two
  tables the differences are entries only amdgpu has (one general register, four more of the
  virtual memory block's, and `GB_ADDR_CONFIG`) and four wider or narrower masks on the same
  registers and values. This driver takes amdgpu's;
- on a model register file, the rule, the order and the unit selection (`GRBM_GFX_INDEX`) left
  reaching every unit;
- of the tables' registers the trace reads one, `CB_CGTT_SCLK_CTRL`, and it held the table's value
  on both GPUs.

**No capture covers the writes themselves,** so they are the one part of the start not compared with
the machine. A capture logging every register access from the common block's hardware
initialisation would cover them, and would show the memory engine as the firmware left it. It needs
another cold boot with an extended logging patch.

**Order within a table** matters for the unit selection and for two PCI Express index pairs: in
the general table (entries 18 and 19) and in the clock gating table (111 and 112), the index
(`0xc`) is written, then part of the data register (`0xd`) is changed.

**At attach,** `drmn` logs which of the settings the firmware has not made, for 41 entries: those
that change part of a register, less the two on the PCI Express data register. The reference reads
those registers early, with the GPU as the firmware left it but for the entries before them. It
never reads the registers it writes whole, most of the clock gating table, and nothing shows that
reading them is safe. A read of the data register without its index would report on whatever the
firmware left the index at. (The first version previewed those two as well, and said the reference
read all of them as the firmware left them.)

**For the trigger:** the read-only checks (18.22) come before `golden::apply`'s first write, as
`prepare` comes before `enable`'s. Golden values set with the run list controller not loaded is a
state only `radeon`'s order vouches for: both captures were made with the controller running.

### 18.24 The third capture: what comes before power management (2026-11-29)

`<capture>/freebsd3` is a third cold boot with `si-smclog-v3.patch`. It adds `SMCEARLY` lines for
the common, memory controller, interrupt, graphics and DMA blocks' setup, with the microcode
uploads left out, and a read of the GPU **before the reference writes anything**. Neither log has a
gap. Its power management lines are as before: **all the Southern Islands tests pass on this third
boot unchanged.**

**What the firmware leaves, both GPUs** (`si::early_tests`):

- **the memory engine stopped and untrained** (`MC_SEQ_SUP_CNTL` 0, `MC_SEQ_TRAIN_WAKEUP_CNTL`
  `0xe0`). The reference loads `tahiti_mc.bin`, starts the engine, and then reads both channels'
  training done (`0xc00000e0`). So requiring a running engine, as 18.22 had it, would always have
  refused;
- the run list controller and the interrupt ring off;
- the link at 8 GT/s: the port register at the snapshot, and `pciconf` before the load. (18.22
  inferred this. The patch's `l 12 0` lines are not a hardware value: the FreeBSD kernel's
  `pcie_capability_read_word` refuses that offset and returns 0.)
- `CB_CGTT_SCLK_CTRL` already `0x100`. But of the 41 golden entries `drmn` previews, the firmware
  had made only 9 on bus 2 and 10 on bus 6, so the first boot should report about 32 not yet made;
- on bus 6, the firmware's picture on display controller 5;
- chip revision 1, and clock pins that leave the timers on the video BIOS's reference clock: what
  the power management replay had to be told (18.16) is now measured.

**The golden settings replay the machine in lockstep** on both GPUs: all 170, in order, reads and
writes. With the set bits masked to the cleared ones, as newer chips do it, the replay fails. This
closes the gap 18.23 left.

**Next: port `gmc_v6_0_mc_load_microcode`.** It is needed before power management, and radeon's
order shows it needs no memory map set first: `si_dpm_setup_asic` loads it before `si_startup`
programs the memory controller. The capture covers its register writes but for the muted upload,
which can be checked against the firmware file. **What this capture cannot say:** the reference
ran `gmc_v6_0_mc_program` (which turns VGA access off) before the load, with the firmware's picture
up on bus 6, and radeon's order does not. Whether memory training disturbs that picture is not in a
register log. The first run is on bus 2, with no display.

**What the skips leave out, measured.** Between the last golden write and the memory controller's
setup, the log has no PCIe port access at all. `si_pcie_gen3_enable` reads the port before it
changes anything, and `si_program_aspm` right after its first check, so **neither touched the GPU**.
Which early return each took is not in a register log. (At 8 GT/s, as this link is, the gen 3
function returns after one port read in any case.) And of the registers the early setup writes,
less the golden settings and the memory engine's loading (343 on each GPU, through the memory
controller, interrupt, graphics and DMA setup), **power management reads or writes none**. A
register in common is not the only way to depend on a step: the memory engine is one such step.
Nothing writes the clock pins.

**The first-boot comparison** (18.17) now uses this capture where it can, so run it with
`AMDGPU_SI_CAPTURE_DIR=<capture>/freebsd3`: the survey against what the firmware left, and `drmn`'s
golden preview lines, now `si golden <bus>: <register> <now> <would be>`, against the list the
capture gives (32 on bus 2, 31 on bus 6), line for line. It has run only on logs made from the
capture, one matching and one lacking a preview line.

### 18.25 S2d: the memory engine's loader (2026-11-29)

`si::memory_engine::load` is `gmc_v6_0_mc_load_microcode`. If the engine is not running, it resets
it, writes the file's 36 register settings and its 7,808 microcode words, starts it, and waits up
to 100 ms for each channel's training. If it is running, nothing is loaded, as in the reference.
Nothing calls it yet.

**Stricter than the reference.** Loading retrains the memory, and nothing undoes that, so every
refusal comes before the first write: memory that takes another file (`MC_SEQ_MISC0`'s top byte
`0x58`, which takes `si58_mc.bin`; the Mac's is `0x50`) and registers that read all ones. A running
engine must report its training done. A training that does not finish is an error, where the
reference does not look, so power management does not start on untrained memory.

**Checked:**

- **against the machine, in lockstep** (`si::early_tests`, the third capture), both GPUs: every
  access from the engine's control read to the second channel's training, and the reference's next
  access is the one after. The microcode words were left out of the log;
- **the words,** against a sum made with `od` from the file's bytes at the header's offset and
  length, apart from this code's reading of the file. A dropped word fails it. Waiting for one
  channel only fails the lockstep;
- **on a model,** the branches the machine did not take: an engine already running (trained or
  not), the other memory kind, no answer, and training that never ends.

**Not checked by any of it:** what training does to a picture being scanned out. The reference also
loads this with the firmware's picture up on the Mac's second GPU, but after
`gmc_v6_0_mc_program` has turned VGA access off, which this driver does not do. `radeon`'s order
loads it first. The first run is on the GPU with no display.

**The start's order, for the trigger:** the read-only checks (18.22), `golden::apply`,
`memory_engine::load`, `dpm::set_up`, `Design::prepare`, `enable`, then the changes (18.21). (An
earlier version of this paragraph said `prepare` could come before the first write. It cannot: it
needs the clock registers that `set_up` reads.)

**The trigger** (18.27) settles what this section had left open: the early refusals, both
interrupt enables, one function for the order, powering off first, and the way back.

### 18.26 S2d: shutting power management down (2026-11-29)

**`Design::disable(hw, running)`** is `si_dpm_disable`, which `radeon`'s copy makes the same calls
as, in the same order. If the controller is not running, it does nothing. Otherwise:

1. the fan's own mode and minimum are put back (kept from the start), and `StopFanControl` is sent,
   on any board with a fan (the Mac's: the video BIOS's no-fan bit is clear);
2. voltage response is cleared, thermal protection turned off, power containment turned off, and
   activity accounting too if a switch had turned it on;
3. spread spectrum is turned off, whether it was on or not, then the protection bit is set again and
   power management's own bit cleared;
4. `ResetToDefaults` is sent, and the controller is reset and its clock stopped;
5. the memory arbiter goes back to its first registers, from whichever set the stopped controller's
   table names. `arbitration::copy_and_switch` now serves both directions, so the lockstep replay
   of the start checks it from the first set to the second.

**Every step is tried** whatever failed before, and the failures are returned afterwards, so a
controller that refuses or does not answer is still stopped. (The reference ignores every result
here.) `running` is `None` after a start that failed, which returns none: what needs it is left out.
The reference does not shut down after a failed start at all. (`enable` and `switch` stay as
strict as before.)

**One failed start it cannot clean up:** one that fails after the arbiter has moved to its second
registers but before the controller starts. `disable` finds no controller running and does nothing.
The second registers hold copies of the first's timings, so the memory runs as before.

**Checked on the model only** (`si::disable_tests`): the order of register writes, messages, the
reset and the clock's stop, read from the reference; each changed register's bits; a start again afterwards; every message refused, and all of them silent;
after a failed start; each arbiter set and an unknown one; a controller not running; a fan of no
duty, and no fan. With shutdown giving up at the first failure, the refusal tests fail. **No
capture has a shutdown,** and `StopFanControl` (`0x5c`) and `ResetToDefaults` (`0x84`) have their
numbers from `ppsmc.h` alone. A measured check would need a logging patch that calls the
reference's disable and enable again on the GPU with no display.

**It does not restore the firmware's state.** After a start, one switch and a shutdown on the
model, these registers hold other values than before (`what_a_shutdown_leaves_changed`): the deep
sleep clock (`0x18b`, `0x19c`), the thermal controller's source, trip points and interrupt masks
(`0x1c0`, `0x1c2`), the fan's tachometer settings (`0x1d7`, `0x1dc`), power management's control
and its timers (`0x1e0`, `0x1e1`, `0x1f0` to `0x1ff`, `0x201`, `0x203`), the display gaps
(`0x20a`), the last message's argument and the estimate's window (`0x221`, `0x22e`), and the
arbiter's clock gating and request (`0x96f`, `0x9fa`). The model starts every register at zero, so
a copy of zeros does not show: the memory register shadows and the second arbiter set are written
too. The golden settings and the memory engine, running and trained, stay. As the reference leaves
it, thermal protection is off, which is also how the firmware had it (the trace's first read of
`0x1e0` is `0x404`).

**So power off after a run, and before one.** Shutdown stops the controller, which lets the
reference's driver start power management again after a restart, as far as its own check goes.
Nothing shows that a start from this state behaves as one from power off, and every capture began
powered off. And a hang or a panic runs no shutdown at all.

**Wired** by the trigger (18.27). `disable` acts on any running controller, including one this
driver never started (the FreeBSD stick's, after a warm restart), so `stop` calls it only where a
trigger run left power management running. The trigger does not stop anyone else's: it refuses.
(Shutdown skips device nodes the kernel adopted; it adopts only its own, such as `nexus`, never
`drmn`'s.)

### 18.27 S2d: the trigger (2026-11-29)

**`si::bring_up`** holds the whole start: its checks, its order and its lifecycle. `drmn`
(its `amd/si/power.rs`) adds only the registers, the files and three sysctls under each D700's
node. None of it runs at attach, which still writes nothing. A run is made on its own kernel thread and logs
each step before making it.

| sysctl `dev.drmn.N.` | |
|---|---|
| `si_power` (write; needs `hw.drmn.debug`, on by default) | `0`: the checks alone. `1` to `5`: the checks, then the steps up to that one: golden settings, memory engine, set up, enable, first switch |
| `si_allow_display` (write 1 or 0) | whether a run may be made on a GPU showing a picture (18.28); 0 unless written |
| `si_shutdown` (write 1) | `Design::disable`, if a run left power management running |
| `si_state` (read) | where this GPU has got to |

**The checks,** all before the first write. The only write is the power controller's index
register, which asking whether the controller runs takes:

- initialised by the firmware; GDDR5; no register read as all ones;
- **as at power on:** the memory engine stopped and the run list controller off, as the third
  capture read them before the reference wrote anything. A warm reboot of AbyssBSD forgets that a
  run was made, but leaves the memory engine running;
- the link at 8 GT/s, from the PCIe capability;
- both interrupt enables off;
- **no display controller on** (bit 0 or bit 16 of `CRTC_CONTROL`), unless `si_allow_display`
  says so. The displays are probed and logged first (18.28), so the checks alone measure the GPU
  with the monitor (bus 6) while refusing it. The refusal keeps the memory retraining off a live
  picture;
- the memory engine's own checks (`memory_engine::check`);
- no power controller running: the trigger never stops one it did not start;
- the video BIOS read. Its leakage table runs against registers that give the leakage register and
  nothing else (`si::leakage_access`); both of the Mac's ROMs stay within that;
- both firmware files parse, and everything power management prepares can be prepared, from a
  first read of the clock registers. `set_up` reads them again, and a run logs it if they differ.

**One run that writes per power-on.** After a refusal nothing has been written and another try is
allowed. After a run, a failure or a shutdown, the lifecycle refuses another until the kernel
restarts, and after a warm restart the "as at power on" check does, once the memory engine was
loaded. (A run stopped after the golden settings alone leaves no engine running, so a warm restart
is not refused then: **power off** is still the rule.) A failure from
`enable` on shuts the controller down. `drmn`'s `stop` (shutdown, reboot, detach) waits for a run in progress (18.28) and shuts down what
one left running.

**Checked on the host:**

- on the controller model (`si::bring_up_tests`): every refusal writes only the index register and
  leaves the GPU untouched; the checks alone can be repeated; a whole run is the steps in order,
  once; each stop point; failures at the memory engine, `enable` and the first switch leave the
  controller stopped;
- **against the machine,** bus 6's GPU through the one function: the golden settings, the memory
  engine's loading, then power management's start, first switch and thermal range, each from its log
  and each log's part used to its end. Without the golden step, with one entry short, or without the
  thermal range, the test fails. Its display is presented to the checks as off, which the real
  checks would refuse. Bus 2's trace renews the range later, after the video switch, so the function
  does not replay it. The checks' own reads are served from what the machine first read.

**Not checked anywhere:** `drmn`'s `amd/si/power.rs` (nothing in QEMU has a D700); that each
step's log line is on the screen before a hang; a first run on bus 2, whose first switch matches the machine's only up
to the thermal range.

**Nothing here can run yet: AbyssBSD has not booted on the Mac Pro** ([MACPRO.md](MACPRO.md) MP4).
The stick also needs `tahiti_smc.bin` and `tahiti_mc.bin` (AMD's firmware, not in this repository)
in `/lib/firmware/amdgpu/`. Heat and the Mac's power limit are watched (18.28). None of that has run on hardware, so **the
first runs are made on an idle machine.**

**What a run logs.** Each step is named and then waited on for a second before it is made: the
saved log buffer and serial port are written as a line is printed, but the screen's terminal draws
later. (That a line is on the screen by then has not been tested on hardware.) A run that wrote
logs the attach's reads again at its end: the survey, the golden preview (after step 1 it should
list none of the 41; anything listed is a finding) and the link. If power management runs, it also
logs the **current power level and temperature** (`0x1e6` bits 4 to 7; `0x1c5` bits 9 to 17, in
degrees). That is the check of step 5 beyond the messages' answers: at idle, with the first switch
made, the reference's GPUs read level 0. If the clock registers `set_up` reads differ from the
checks' reading, the run logs `ClocksChanged` and uses the later ones; a difference in the first
boot's survey in those registers (`0x180` to `0x189`, `0xae8` to `0xaf4`) would show first.

**Step 1 stays where no reference does.** `radeon` goes from the golden settings to starting power
management in milliseconds, with the run list controller off. A run stopped after step 1 is the
first time anything stays in that state.

**The firmware** is `tahiti_smc.bin` (SHA-256
`6fa1ebd7df9eabfe5764e3f4f1791bfb87a0c9ba970698680bf276b71e5cfa51`) and `tahiti_mc.bin`
(`d33b357cce7af8eabea0fa22197131e7a337fd4201a8cff96ad288cd882af533`), from FreeBSD's
`drm-kmod-firmware` (itself from linux-firmware), as the fork on this machine uses them.

**The first run** (once MP4 is done):

1. Power off. Boot AbyssBSD from the stick, and pass the survey comparison on the saved messages
   (18.17, 18.24).
2. `sysctl dev.drmn.0.si_power=0`, and the same for `drmn.1`. The GPU with the monitor must say
   what its display is (`Displays`, expected: controller 5, a bit mask of `32`, and a blank of
   about 461 µs) and then refuse with `DisplaysOn`; the other must pass with `Checked`. Any other
   refusal, or another blank, stops here.
3. On the GPU without a display, one run per power-on, each from power off, until one finishes:
   `si_power=1` (golden), then `2` (memory engine), `3`, `4`, and `5` (first switch). Save the
   messages after each. With `5`, the log says the watching has begun; at idle it should then say
   nothing more.
4. After step 4 or 5, `sysctl dev.drmn.N.si_shutdown=1`, and check `si_state`.
5. Power off. Do not warm-boot into FreeBSD or macOS after a run.

### 18.28 S2d: heat, the Mac's power limit and the displays (2026-11-29)

**Watching** (`si::thermal`, `Power::supervise`). The reference reacts to the GPU's two thermal
interrupts and, with the fork's change, to the Mac's limit. Nothing here handles the GPU's
interrupts, so `drmn` runs a thread per running GPU that looks **every second**. `asmc`'s listener
only wakes it, and the thread reads `asmc::platform_limit()` itself. `asmc` calls the listener
without a context that could switch anything, and its first call, made at registering, may arrive
after a later change's.

The rule is the reference's (`amdgpu_dpm_thermal_work_handler`, the trip points of
`si_thermal_set_temperature_range`):

- hot from **120 °C** until below **90 °C**;
- the same handler runs when the limit changes, and takes the temperature alone: at 90 °C or more
  is hot, so **a limit lifted from a warm GPU leaves it held back** until it cools;
- a sensor that reads all ones is taken for hot.

Only what changes is said to power management, the GPU's heat before the limit, so that lifting
the limit from a warm GPU does not for a moment allow every level. A limit already on is applied at
the first look after the first switch, as `si_dpm_hw_init` does. A switch that fails while watching
shuts power management down (`Abandoned`): it may leave the controller halted. A run stopped after
`enable` is not watched. `Power::start` says whether the call began something to watch, and `drmn`
keeps one watcher: a later write to `si_power`, refused, starts no second. (The first version did.) **Slower than the reference:** up to a second for heat, where it has an
interrupt. The limit arrives as soon as `asmc` says it. The controller's own thermal protection is
set up either way.

**The display probe** (`si::display`) reads only. It gives the controllers that are on and the
first one's vertical blank. The reference takes the blank from the mode it set. Nothing here set
the mode, and the pixel clock is in none of the display controller's registers, so **the frames
are timed:** the blank is its lines' share of a frame. Two runs of eight frames each are timed, the
shorter is taken and rounded down, and they must agree to 0.5 %. A thread kept from looking can
then only make the answer short or lost, never long. (With one run only, a stall of 20 ms gave
471 µs for 461.) A blank that cannot be measured is **0**, which the policy treats as too short to
change the memory clock in: every level then runs the top memory clock, so it never changes between
them. On the Mac's second GPU as the third capture's snapshot read it
(2560 by 1440 in 1481 lines, at the 59.95 frames a second of a 241.5 MHz clock, which no register
read gives), it finds controller 5 and **461 µs**, the reference's figure. That is 11 µs over the
450 µs that decides whether the memory's clock may change, so **the first boot's `si_power=0` run
should be compared with it.**

**Runs on a GPU with a picture** are an opt-in (`si_allow_display`). With one, the start follows
the machine's trace: the first switch with no display, the thermal range, then the displays found
(on bus 6 the trace's later monitor update). **What the last of those does depends on the blank.**
At 461 µs the levels do not change, so the controller is only told of the display. At 0 (not
measured) they do: one more switch, to levels that all run the top memory clock, which raises the
memory's clock once **while the picture shows**. (The first switch, with no display said, is as
traced either way.) **Still unverified, and the reason it is off:** the
memory engine's loading retrains the memory under the live picture, which the reference did on this
machine only after turning VGA access off. The firmware's picture is also on controller 5, while
the reference had moved it to controller 0 by its first switch, so the slow clock's selection is
written here where it was not traced (the model covers that write).

**`stop` no longer skips a shutdown.** It ends the watching, waits for whoever has the state (up
to 30 s), then shuts down. `si_state` reads the words last put back and takes nothing.

**Checked:** the heat rule and the watching on the host (what is sent for each change, nothing
when nothing changes, the order, a failed switch); the Mac's power limit toggle of the second
capture, on both GPUs, now through the watching, with its temperature read answered at 55 °C; the
probe against the reference's formula and against stalls. Said at every look, the replay and the
model test fail; said in the other order, or with warm not hot at a change, the model test does.
**Not checked:** `drmn`'s thread, listener and `stop` wait, and anything on hardware.

**The controller's lifecycle** is checked while running (`bring_up::Power`, and the consumed
`Running`), not by types for stopped, running and halted. That finer typestate is not done: a halt
is only ever followed by a resume inside one sequence, and a sequence that fails between them ends in
shutdown.

**What is left of S2d needs the Mac booted:** the first run (18.27), then a GPU with its picture,
and the measurements those give.

## 19. Review of `drivers/gpu` against this design (2026-12-09)

Method: every path this document names was checked against the tree, every crate's dependencies and size
were listed, and the places where two drivers do the same job were read side by side. No production code
was changed.

### 19.1 Drift, corrected above

- **`sys/fence` does not exist.** Fences, timeline objects, reservations, sync files and the software sync
  timeline are modules of `sys/drm` (`syncobj.rs`, `resv.rs`, `sync_file.rs`, `sw_sync.rs`). Sections 3
  and 9 and the M-G.2 row now say so. There is no `FenceSignalCx` type; the rule of 5.3 is kept by
  the drivers' own signalling paths (checked by review, not by a type: see 19.3).
- **`lib/dp` does not exist.** DisplayPort AUX, DPCD and link training are inside
  `drivers/gpu/cix/sky1-dp-tx` (`aux.rs`, `dpcd.rs`, `link.rs`, with the simulator `sim.rs`). The first
  second user (the Radeon's DisplayPort, or a Mali board's) makes it a shared library; until then it stays.
- **`unsafe` is forbidden in `drivers/gpu`, and is:** every crate under it has `forbid(unsafe_code)` and no
  `unsafe` block. Section 9's table is right.
- **Not in the document at all:** `drivers/gpu/virtio/gpu` (the 2D, Venus and virgl driver, 3,700
  lines: only the phasing rows mention it), `drivers/gpu/vgapci` (the PCI attach glue for the Radeon),
  and `drivers/gpu/firmware/fb-console`. Sections for them are due: the virtio one is the render
  node's reference for a ring-fed device (5.3, 6) and is what the Venus work of M-G.3 added to.
- `drivers/gpu/drm/amd` in 18.1 is the *reference* tree's path, not ours.

### 19.2 Duplicated components, and where they belong

Ranked by how many drivers repeat them and how little differs:

1. **Publishing the DRM identity (`dri.rs`).** `panthor`, `linlondp` and `virtio-gpu` each carry a ~65-line
   `dri.rs` that adds `hw.dri.<unit>.busid`, `.modesetting` and `dev.drm.<minor>.busid`; the Radeon's
   `drmn/src/amd/rdna2/mod.rs` does the same inline. They differ by one flag and one string. This is
   `sys/drm`'s job: `DrmDriver` already knows its unit, its minors and whether it has a render node, so
   it can publish them when the card is registered (a `busid()` method, with `modesetting` from
   `kms()`). Four copies go.
2. **A fence that a device's answer completes.** `virtio-gpu`'s `Completion`, `panthor`'s `JobFence`,
   `drmn`'s `JobFence`, `sw_sync`'s `Point` and the syncobj `Done` all hold "a done flag or a number, a
   list of waiters to wake once, and a wait that sleeps on a queue with a timeout". The `register`
   race (finished before it was asked: wake at once) is hand-written in `Completion`; the others rely on
   their device's wake list. A `sys/drm::fence::Signal` (flag, waiters, `complete()`, a `wait` over a given
   `WaitQueue`) serves the flag-style fences, and is the type 5.3 asks for: `complete()` takes no lock
   that allocates. The number-style fences (a ring's sequence word) keep their `signaled`.
3. **The fake mode of a display with no timings.** `gop-kms`, `amd/kms` (for its fallback) and
   `virtio-gpu` each build the same `Mode` for a width and height (sync equals active, 60 hertz, no
   blanking). `Mode::framebuffer(width, height)` in `sys/drm` replaces three.
4. **First-fit range allocators.** `virtio-gpu`'s `Region` (host-visible memory), `panthor`'s `VaRange`,
   the Radeon's `vram.rs` and `nvgpu`'s `mem::Region` hand out ranges first fit and coalesce. A page-granular
   `RangeAlloc` in `sys/vm::dma` (or `sys/drm`) with the host-visible one's tests serves all four; the Radeon's and
   panthor's keep their extra policy (alignment, per-VM state) on top.
5. **Ioctl argument access.** Every render driver (`virtio-gpu`, `panthor`, `amdgpu`'s `uapi.rs`, `nvgpu`) has
   its own `u32_at`/`u64_at`/`put_u32` over a byte slice. A small `drm::uapi::Args` reader/writer in
   `sys/drm` ends that, and is where bounds checks (no panics on user input) are done once.
6. **Mode-setting hand-off checks** are already shared (`kms-check`, `edid`, `drm-fourcc`): no change.

Not duplicates (different hardware, shared only in shape): the rings (`gcring`, `sdma`, panthor's `ring`,
virtio's queue), the page-table encoders, and the firmware loaders. Sharing these would be a premature
abstraction; the common surface is `DrmDriver`, `IoctlCx`, `Gem` and `Fence`, which they already use.

### 19.3 Order of work (no code yet)

1. Move the identity publication into `sys/drm` (item 1), deleting the four copies. It touches every
   card and needs the boot tier on both architectures and the Radeon's X870E check, so it goes with a
   phase's closing runs, not alone.
2. `Signal` and `Mode::framebuffer` (items 2, 3): small, and host-testable in `sys/drm`.
3. `RangeAlloc` and `Args` (items 4, 5), moving each driver over with its own tests as the guard.
4. Write the two missing sections (virtio-gpu; `vgapci`), and fold 19.1 into 3 and 9 once the moves land.

