#!/bin/sh
# SPDX-License-Identifier: BSD-2-Clause
# Many GPU clients at once on the Orange Pi (docs/GRAPHICS.md): with more clients than the GPU has
# command-stream group slots (8) or address spaces (7), the extra ones wait for a group that is idle,
# and every client finishes. Needs gl_frames (gl_frames.c) and the harness libdrm in /root.
# many.sh N FRAMES: N concurrent gl_frames clients on the render node; reports each one's last line.
N=${1:-10}; F=${2:-2000}
export LD_LIBRARY_PATH=/root/harness/libdrm
rm -f /root/glf.*.log
i=1
while [ $i -le $N ]; do
  /root/gl_frames /dev/dri/renderD128 $F > /root/glf.$i.log 2>&1 &
  i=$((i+1))
done
wait
i=1
while [ $i -le $N ]; do echo "client $i: $(tail -n 1 /root/glf.$i.log | cut -c1-110)"; i=$((i+1)); done
dmesg | grep -a -i 'panthor0' | tail -8 | cut -c1-150
