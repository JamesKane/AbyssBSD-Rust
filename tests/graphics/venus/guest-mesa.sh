#!/bin/sh
# Builds the Venus (virtio-gpu Vulkan) driver in the guest, as the test image
# does: FreeBSD 15.1's packages carry no Venus, so this uses Mesa 26.2.2's own
# source. Run it in the guest, with Mesa's tarball at /root/mesa.tar.xz and
# the packages `meson ninja glslang py312-mako py312-yaml wayland
# wayland-protocols libdrm vulkan-loader vulkan-headers` installed.
#
# One change to Mesa is needed: its FreeBSD thread identifier is
# `syscall(SYS_thr_self)`, which passes no argument to a call that writes the
# identifier through a pointer, so the identifiers are garbage, and the
# present thread of the window system integration deadlocks on its own lock.
# `pthread_getthreadid_np()` is the right call.
set -e
cd /root
tar xf mesa.tar.xz
sed -i '' 's#return syscall(SYS_thr_self);#extern int pthread_getthreadid_np(void); return (pid_t)pthread_getthreadid_np();#' \
    mesa-26.2.2/src/virtio/vulkan/vn_common.h
python3 - <<'PY'
# FreeBSD has no CLOCK_MONOTONIC_RAW (the port aliases it to the fast clock).
p = 'mesa-26.2.2/src/vulkan/wsi/wsi_common_wayland.c'
s = open(p).read()
s = ('#include <time.h>\n#if !defined(CLOCK_MONOTONIC_RAW) && defined(CLOCK_MONOTONIC_FAST)\n'
     '#define CLOCK_MONOTONIC_RAW CLOCK_MONOTONIC_FAST\n#endif\n') + s
open(p, 'w').write(s)
PY
meson setup venus-build mesa-26.2.2 -Dbuildtype=release -Dvulkan-drivers=virtio \
    -Dgallium-drivers= -Dplatforms=wayland -Dllvm=disabled -Dopengl=false \
    -Dglx=disabled -Degl=disabled -Dgbm=disabled -Dgles1=disabled -Dgles2=disabled
ninja -C venus-build src/virtio/vulkan/libvulkan_virtio.so
cat > /root/venus_icd.json <<EOF
{"ICD":{"api_version":"1.4.354","library_arch":"64","library_path":"/root/venus-build/src/virtio/vulkan/libvulkan_virtio.so"},"file_format_version":"1.0.1"}
EOF
