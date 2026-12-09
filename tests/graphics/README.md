# Graphics acceptance (docs/GRAPHICS.md §14)

Stock Wayland and Sway from FreeBSD 15.1 packages, unmodified, on the card under test.

- `sway.conf`: two windows, `foot` running `fastfetch`, and `foot` running glmark2's jellyfish scene
  with its frame rate on screen. glmark2 2023.01 (the 15.1 package) has no `--show-fps`; the scene
  option is `-b jellyfish:show-fps=true`, and `--run-forever` loops it.
- `run-sway.sh`: starts Sway with a private `seatd`, the pixman renderer and software cursors, and
  logs to `/var/log/sway.log`. The log says what drew the capture: wlroots' `Creating pixman
  renderer`, and glmark2's `GL_RENDERER` (`llvmpipe`).
- `accept-x86_64-gop-kms.png`: the capture, taken with `grim` on the machine under test:
  `simpledrm` (`drivers/gpu/firmware/gop-kms`) in QEMU on x86_64, 1280x800, Sway 1.12, wlroots 0.20.2, Mesa
  26.2.2 llvmpipe. The jellyfish runs at about 400 frames a second.
- `accept-aarch64-gop-kms.png`: the same on arm64 (`virt` with `ramfb`, 800x600, under emulation, so
  the jellyfish runs at about 7 frames a second).

- `accept-x86_64-virtio-gpu.png`: the same on `virtio-gpu` 2D (`drivers/gpu/virtio/gpu`) in QEMU on
  x86_64, 1280x800, the jellyfish on llvmpipe. Outside the part that moves, QEMU's dump of the
  device's screen is `grim`'s, pixel for pixel.
- `accept-aarch64-virtio-gpu.png`: the same on arm64 (`virt`, `virtio-gpu-pci` and the firmware's `ramfb`, under
  emulation; Sway runs on the `virtio-gpu` card, 1280x800, jellyfish at about 6 frames a second). Also
  run behind the SMMU (`--iommu`): the same result.
- `accept-x86_64-amd-display.png`: the same on the X870E, on the Radeon 610M's display (`amd-display`,
  `drivers/gpu/amd/kms` through `drivers/gpu/drmn`) at 1920x1080, Sway 1.12, Mesa 26.2.2 llvmpipe, the jellyfish at
  about 549 frames a second. fastfetch lists both the GeForce RTX 4070 and the AMD Raphael.
- `kmsflip.c`: a client with raw ioctls and no libdrm that sets the mode and flips between two buffers on a card
  (`kmsflip [node [hold-seconds]]`).

## Running it

```sh
cargo xtask graphics --arch x86_64 --disk disk-board.img --key devvm_key [--install] [--out DIR]
    [--virtio-gpu]
```

`--virtio-gpu` adds a `virtio-gpu` display, runs Sway on it, and also compares QEMU's dump of that
display with what `grim` read: two dumps a second apart must differ somewhere, and outside the
rectangle that moved the display must show what was drawn.

### igt

```
cargo xtask graphics --arch x86_64 --disk disk-board.img --key devvm_key --igt [--install]
```

Boots with `virtio-gpu` as the only card and runs the driver-independent programs of
`igt-gpu-tools` from the 15.1 packages (`igt/run.sh`). `drm-kmod` has no `virtio-gpu` driver, so
there is no FreeBSD result to compare case by case (docs/GRAPHICS.md §11): the run passes if every
failure is in `igt/known-failures.txt`, each a Linux behaviour FreeBSD does not have, and every
listed case still fails. `igt` insists on a `debugfs`; an empty `tmpfs` at `/debug` stands in, and
nothing that passes reads it.

2026-12-08, x86_64: 277 passed, 60 skipped, 7 known failures. The skips are tests for Intel
hardware and Intel tilings. `syncobj_wait` and `syncobj_timeline` run on `/dev/sw_sync`, a
root-only timeline device that `sys/drm` makes with the first card (Linux has it in its debugging
file system); it found five real faults in the synchronization objects, all fixed. Four of the
failures are the `*-interrupted` cases: `igt` makes its timer with `SIGEV_SIGNAL |
SIGEV_THREAD_ID`, which is 5 on FreeBSD and which `timer_create` refuses there too. They run last,
each case in its own process, because a failed one leaves `igt`'s hook set and crashes the next.

Boots the image in QEMU (a snapshot, unless `--install`, which also installs the packages),
starts Sway, takes the capture with `grim`, and checks the logs: the pixman renderer, a successful
modeset commit, and glmark2 on llvmpipe. The capture, `sway.log` and `glmark2.txt` go to `--out`
(default `build/graphics`). ssh is key only and never prompts.

## Making the image (a development guest, QEMU with KVM on the workstation)

```sh
# On the build server's side: an installed root with 6 GiB free, root's key, DHCP and sshd.
ABYSS_ROOT_FREE=6g ABYSS_REMOTE_DIR=abyss/mg-src cargo xtask --remote image --arch x86_64 \
    --release --root board --authorized-key "$(cat key.pub)"
rsync -S abyss-build:abyss/mg-src/build/x86_64/disk-board.img .
cargo xtask run --arch x86_64 --release --disk disk-board.img --forward 2222:22 \
    --qmp /tmp/vm.qmp --mem 4G --smp 4
# In the guest (ssh -p 2222 root@127.0.0.1, key only):
pkg install -y sway foot fastfetch glmark2 grim seatd mesa-dri mesa-libs dejavu
sh run-sway.sh &
XDG_RUNTIME_DIR=/var/run/xdg WAYLAND_DISPLAY=wayland-1 grim /root/accept.png
```

A new kernel goes into a running development guest by copying it over `/boot/kernel/kernel` and
rebooting it; QEMU exits on reboot (`-no-reboot`), so start it again.

## Not yet

The two reference machines. The boot tier has cases with a `virtio-gpu` device (`x86_64-virtio-gpu`,
`aarch64-virtio-gpu`, `aarch64-iommu-virtio-gpu`), which check that the driver attaches and takes the
console; nothing there draws with Sway, because the packages come from the network and need a
prepared image.

## Panthor on the Sky1 (docs/GRAPHICS.md §17)

- `panthor/pt_job.c`: the render node by raw ioctls, no Mesa. It runs a job that adds 5 to a
  word and waits on its syncobj; with `fault`, it also runs a stream at an unmapped address and
  checks that the group reports fatal (`pt_job [rounds [fault]]`). `panthor/panthor_drm.h` is
  Collabora's MIT uAPI header, which libdrm 2.4.134 does not install.
- `panthor/gles_probe.c`: GBM, EGL and GLES 2 on a node. It prints the renderer, then clears and
  draws a triangle and checks the pixels (`gles_probe [node]`).
- `panthor/gl_frames.c`: GL frames with no display, timed every 100 frames, to show a render
  path that slows down (`gl_frames [node [frames [upload]]]`; `upload` adds a texture upload per
  frame).
- `panthor/libdrm-platform/`: **a test harness.** It builds libdrm 2.4.134 with a platform-device
  patch into `/root/harness/libdrm` on the board. Stock 15.1 libdrm describes only PCI devices, so
  stock Mesa cannot find this GPU.
  `build.sh libdrm-2.4.134.tar.xz root@board [known_hosts]`.
- `panthor/run-sway-panthor.sh`: Sway with `WLR_RENDERER=gles2`, komeda's card for the display,
  and panthor's render node, through the harness libdrm. It uses `sway.conf` and logs to
  `/var/log/sway.log`.
- `accept-aarch64-panthor-sway.png`: the capture on the Orange Pi 6 Plus at 1680x1050.
  - Sway 1.12, Mesa 26.2.2 panfrost: `Mali-G720 MC10 (Panfrost)`, OpenGL ES 3.1.
  - The jellyfish holds about 4,100 frames a second over 90 s.
  - Taken through the harness libdrm, so it is not the stock-package acceptance.

## What the `virtio-gpu` driver does besides 2D, and how it was seen

- **The console** is drawn into a framebuffer of the driver's own, which a thread has the device copy 25
  times a second while the console is what the display shows. With no firmware framebuffer (a QEMU
  with no VGA), `vt` starts on it, so the boot messages before the driver attached are not on the
  display. Only a `virtio-vga` (VGA class) retires the firmware's card.
- **Resizes:** `ABYSS_QEMU_VNC=127.0.0.1:77 cargo xtask run ... --virtio-gpu` and a VNC client that sends
  `SetDesktopSize` (QEMU turns it into a configuration change). The console follows (each resize leaves
  the old 4 MB framebuffer, which `vt` maps for good) and Sway logs the hot plug; Sway keeps its mode
  until told another.
- **The hardware cursor:** Sway with `WLR_NO_HARDWARE_CURSORS=0` logs `DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT
  supported`, and a VNC client that asks for rich cursors is sent the 64 by 64 image with its hot spot.
- `ABYSS_QEMU_EXTRA` adds arguments to QEMU's command line (debugging).

## Venus: Vulkan on the virtual GPU (docs/GRAPHICS.md M-G.3)

`cargo xtask run --arch x86_64 --venus ...` starts QEMU with `virtio-gpu-gl-pci,venus=on,blob=on,hostmem=512M`, a
memfd memory backend and `egl-headless`. On a host with several Vulkan drivers, `--venus` points the host at one
that can give mappable host-visible memory (`VK_DRIVER_FILES`, RADV here: the NVIDIA proprietary driver cannot,
and the host answers the blob's mapping with an error).

The guest has no Venus in its packages (15.1's `mesa-dri`), so `venus/guest-mesa.sh` builds Mesa 26.2.2's
driver. It carries one change, a thread identifier call that FreeBSD's port of Mesa gets wrong (the present
thread deadlocks on its own lock). Then:

- `VK_ICD_FILENAMES=/root/venus_icd.json vulkaninfo` lists the host's devices; `venus/compute.c` runs a compute
  shader on a chosen one and checks the result.
- `WLR_RENDERER=vulkan run-sway.sh` is Sway on wlroots' Vulkan renderer over Venus. Its buffers come from GBM
  on Zink (`MESA_LOADER_DRIVER_OVERRIDE=zink`, set by the script), because the host can pass a buffer to the
  Venus context only if that context made it: the classic resources of the `virgl` driver (which the driver
  also supports, for OpenGL) have no descriptor, as QEMU gives virglrenderer its own EGL display and so no
  GBM device. `vkcube --wsi wayland` and `glmark2-es2-wayland` (Zink over Venus) then run under it
  (`accept-x86_64-venus-sway.png`: 138 frames a second on the jellyfish scene).
- **Vulkan CTS** (1.4.7.1, built on the build server with `-DDEQP_TARGET=surfaceless -DDEQP_DISABLE_VK_VIDEO_TESTS=ON`
  and copied into the guest with its `vulkan/` data directory; run with `VK_ICD_FILENAMES=/root/venus_icd.json
  ./deqp-vk --deqp-case='dEQP-VK.<group>.*'`), on the host's RADV device through Venus, 2026-12-09, x86_64, no
  failures: `api.smoke` 8/8, `api.device_init` 244 passed, `api.info` 7264, `api.command_buffers` 129, `api.buffer`
  3075, `api.object_management` 453 (+4 quality warnings), `compute.pipeline` 4589, `draw.renderpass` 11630,
  `binding_model.descriptor_copy` 287, `texture.explicit_lod.2d` 380, `ubo` 13240, `synchronization.basic` 29/29,
  `memory.allocation.basic` 102/102, the rest "not supported" by the device. The full runs that followed, also with
  no failures: `synchronization.*` (`basic` 29, `timeline_semaphore` 2880, `signal_order` 740, `cross_instance` 736,
  `internally_synchronized_objects` 2, `op.single_queue` 7324; `synchronization2.*` 26 + 2873 + 13667),
  `memory.mapping` 4466, `api.object_management` 453, and `pipeline.monolithic` 242,507 passed with 2 failures,
  both calibrated timestamps on the raw monotonic clock (`calibration_test`, `host_domain_test`): FreeBSD has no
  `CLOCK_MONOTONIC_RAW`, so Mesa's clock domains differ from the CTS's, a userland portability matter.
  The CTS found four driver bugs, all fixed: `EXECBUFFER` with no commands was refused (a queue's wait for idle,
  and the `glmark2` `DEVICE_LOST` at exit); a full host-visible region failed a map before the host had answered
  the unmaps of buffers just closed (`memory.mapping`); a 64-entry control queue (21 commands) starved the
  timeline semaphore groups (now 256 entries, 85 commands); and answers collected by a command that was waiting for
  its own were dropped without finishing their fences (a hang in `internally_synchronized_objects`).
- **Explicit sync** (2026-12-09, x86_64): stock wlroots 0.20 logs `DMA-BUF sync_file import/export not supported` and
  turns off `linux-drm-syncobj-v1`: it enables the protocol only for a Linux build, `uname -s` of `Linux`, and a
  kernel of 5.20 or newer, and `uname -s` stays FreeBSD (os-identity decision). `venus/guest-wlroots.sh` builds
  0.20.2 in the guest with that check allowed on FreeBSD (header shims for the dma-buf and sync file requests,
  one line in `render/dmabuf_linux.c`, one in `render/meson.build`). With it Sway on `WLR_RENDERER=vulkan` starts
  without the "disabling linux-drm-syncobj-v1" message, so the manager is created (our kernel passes its
  `DRM_CAP_SYNCOBJ_TIMELINE` and `SYNCOBJ_EVENTFD`-returns-`ENOENT` probes), and `vkcube --wsi wayland` runs 35 s
  under it with no error from the driver. The port needs the patch; no kernel change was required.
  A `WAYLAND_DEBUG=client` trace of `vkcube` shows Sway advertising `wp_linux_drm_syncobj_manager_v1`; Mesa binds
  it only for its format and image-count queries and never for the window's surface (no `get_surface`,
  `set_acquire_point` or `set_release_point`), so vkcube's frames go out with implicit sync. That is Mesa's Venus
  window system code: it uses explicit sync only when the driver exports timeline semaphores as opaque descriptors
  (`wsi_device_supports_explicit_sync`), and Venus sets `external_timeline_semaphore_handles = 0`
  (`vn_physical_device.c`), so no Venus client can use it, whatever the kernel offers. That is Mesa's design, not
  ours; the compositor side (advertised, sync file import/export, KMS fences) is what this checks.
- **aarch64** (2026-12-09; QEMU `virt` under emulation on the x86_64 host, the host side being the same RADV
  device): the Venus driver and `deqp-vk` were built natively on the Orange Pi 6 Plus (FreeBSD 16-CURRENT; 2.5
  minutes for Mesa, with `venus/guest-mesa.sh`'s two changes) and run in the 15.1 aarch64 guest, which has no
  Venus package either. `vulkaninfo` lists the device; Sway on the Vulkan renderer, `vkcube --wsi wayland` and
  glmark2 on Zink draw (`accept-aarch64-venus-sway.png`; 0 frames a second is the emulation, and Sway needs
  `WLR_DRM_DEVICES=/dev/dri/card1`, as `card0` is the firmware's `simpledrm`). CTS on it, no failures:
  `api.smoke` 8/8, `api.device_init` 244, `synchronization.basic` 29/29, `memory.allocation.basic` 102/102,
  `ubo.single_basic_type` 3384, `compute.pipeline.basic` 78, `binding_model.descriptor_copy` 287. Builds on
  16-CURRENT need the guest's libc++ linked statically (`-nostdlib++` with `/usr/lib/libc++.a` and
  `libcxxrt.a`), as 16's has symbols 15.1's lacks, and CTS's `-DDE_CPU=DE_CPU_ARM_64` (it assumes x86_64).

  A later aarch64 batch (current kernel, emulated; a guest still holding the 64-entry queue lost the device in
  `timeline_semaphore` as x86_64 had): `synchronization.timeline_semaphore` 2880, `synchronization.basic` 29,
  `memory.mapping` 4466, `api.object_management` 453 (+4 quality warnings), no failures.