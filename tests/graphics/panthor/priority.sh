#!/bin/sh
# SPDX-License-Identifier: BSD-2-Clause
# GPU priority on the Orange Pi: one measured client (GL_PRIO=high|medium|low) beside 8 flooding
# clients. High finishes in about a second where medium takes 1.5 to 4.3 s; low is starved while the
# flood runs (strict priority), so it is not measured here.
export LD_LIBRARY_PATH=/root/harness/libdrm
N=/dev/dri/renderD128
PIDS=""
for i in 1 2 3 4 5 6 7 8; do /root/gl_frames $N 2000000 upload > /dev/null 2>&1 & PIDS="$PIDS $!"; done
sleep 3
for r in 1 2 3; do
  for p in medium high; do
    GL_PRIO=$p timeout 40 /root/gl_frames $N 1000 upload > /root/m.log 2>&1
    printf "%s %s | " $p "$(tail -n 1 /root/m.log | sed "s/.* in //")"
  done; echo
done
kill $PIDS 2>/dev/null; wait 2>/dev/null
