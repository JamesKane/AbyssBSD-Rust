#!/bin/sh
# Builds wlroots 0.20.2 in the guest with explicit sync (linux-drm-syncobj-v1) switched on.
# Stock wlroots enables it only for `uname -s` = Linux and a Linux build; AbyssBSD keeps
# `uname -s` = FreeBSD, and our kernel has the dma-buf sync file, syncobj timeline and
# SYNCOBJ_EVENTFD requests it needs. Run in the guest as root; then
#   LD_LIBRARY_PATH=/root/wlr-build/wlroots-0.20.2/build WLR_RENDERER=vulkan sway
set -e
mkdir -p /root/wlr-build/shim/linux && cd /root/wlr-build
fetch -q -o w.tar.gz https://gitlab.freedesktop.org/wlroots/wlroots/-/archive/0.20.2/wlroots-0.20.2.tar.gz
tar xf w.tar.gz
cd shim/linux
echo '#include <dev/evdev/input.h>' > input.h
echo '#include <dev/evdev/input-event-codes.h>' > input-event-codes.h
echo '#define KERNEL_VERSION(a,b,c) (((a) << 16) + ((b) << 8) + (c))' > version.h
cat > dma-buf.h <<'H'
#include <sys/types.h>
#include <sys/ioctl.h>
#include <stdint.h>
#define DMA_BUF_BASE 'b'
#define DMA_BUF_SYNC_READ (1 << 0)
#define DMA_BUF_SYNC_WRITE (2 << 0)
struct dma_buf_export_sync_file { uint32_t flags; int32_t fd; };
struct dma_buf_import_sync_file { uint32_t flags; int32_t fd; };
#define DMA_BUF_IOCTL_EXPORT_SYNC_FILE _IOWR(DMA_BUF_BASE, 2, struct dma_buf_export_sync_file)
#define DMA_BUF_IOCTL_IMPORT_SYNC_FILE _IOW(DMA_BUF_BASE, 3, struct dma_buf_import_sync_file)
H
cat > sync_file.h <<'H'
#include <stdint.h>
#include <sys/ioctl.h>
struct sync_merge_data { char name[32]; int32_t fd2; int32_t fence; uint32_t flags; uint32_t pad; };
#define SYNC_IOC_MAGIC 62
#define SYNC_IOC_MERGE _IOWR(SYNC_IOC_MAGIC, 3, struct sync_merge_data)
H
cd /root/wlr-build/wlroots-0.20.2
# Allow the check on FreeBSD (the kernel number is 15 or 16, past 5.20).
python3.12 - <<'PY'
p='render/dmabuf_linux.c'
s=open(p).read()
a='if (strcmp(utsname.sysname, "Linux") != 0) {'
assert a in s
open(p,'w').write(s.replace(a,'if (strcmp(utsname.sysname, "Linux") != 0 && strcmp(utsname.sysname, "FreeBSD") != 0) {'))
PY
sed -i '' "s/has_dma_buf_import_sync_file and target_machine.system() == 'linux'/has_dma_buf_import_sync_file/" render/meson.build
CFLAGS="-I/root/wlr-build/shim" meson setup build -Dbuildtype=release -Dexamples=false -Dxwayland=enabled -Dwerror=false
ninja -C build
