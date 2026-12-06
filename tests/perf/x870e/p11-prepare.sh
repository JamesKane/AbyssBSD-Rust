#!/bin/bash
# SPDX-License-Identifier: BSD-2-Clause
# Puts what suite p11 builds from onto AbyssBSD's root (the one userland both
# sides run, tests/perf/x870e/perf-run.sh): the build server's Rust toolchain
# in /opt/rust, the release's sources in /usr/src, and an empty /usr/obj and
# /root/abyss. Done from stock FreeBSD with the root mounted for the
# time; only the media NVMe is written. Safe to repeat: it stops when
# /opt/rust/bin/cargo and /usr/src/Makefile are there.
#
# Usage: ABYSS_BOARD=addr p11-prepare.sh WORKDIR   (WORKDIR holds the host keys
# as freebsd_known_hosts and abyss_known_hosts)
set -eu
S=${1:?usage: p11-prepare.sh WORKDIR}
B=${ABYSS_BOARD:?set ABYSS_BOARD to the address of the X870E}
BUILD=abyss-build
SSHOPT="-o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=5 -o ServerAliveInterval=15 -o ServerAliveCountMax=4"
fb() { timeout "${T:-120}" ssh $SSHOPT -o UserKnownHostsFile=$S/freebsd_known_hosts root@$B "$*"; }
fb 'camcontrol identify nda1' 2>/dev/null | grep -qiE 'serial number:? +24413C804394' ||
	{ echo "$0: $B is not the X870E in stock FreeBSD (or $S lacks its host keys)" >&2; exit 1; }
[ "$(fb 'sysctl -n kern.ident')" = GENERIC ] || { echo "$0: the machine is not in stock FreeBSD" >&2; exit 1; }
fb 'mkdir -p /mnt/aroot; df /mnt/aroot | grep -q abyssroot || mount /dev/gpt/abyssroot /mnt/aroot'
trap 'fb "umount /mnt/aroot" || true' EXIT
if fb 'test -x /mnt/aroot/opt/rust/bin/cargo && test -f /mnt/aroot/usr/src/Makefile'; then
	echo "already prepared"
else
	echo "toolchain"
	TC=$(ssh $SSHOPT $BUILD 'ls -d ~/.rustup/toolchains/1.99.0-*-freebsd')
	ssh $SSHOPT $BUILD "tar -cf - -C $(dirname "$TC") $(basename "$TC")" |
		T=3600 fb "mkdir -p /mnt/aroot/opt && tar -xf - -C /mnt/aroot/opt && rm -rf /mnt/aroot/opt/rust && mv /mnt/aroot/opt/$(basename "$TC") /mnt/aroot/opt/rust"
	echo "sources"
	ssh $SSHOPT $BUILD 'cat ~/abyss/perf/dist/src.txz' | T=3600 fb 'tar -xJf - -C /mnt/aroot'
fi
fb 'mkdir -p /mnt/aroot/usr/obj /mnt/aroot/root/abyss; df -h /mnt/aroot; ls /mnt/aroot/opt/rust/bin | head -3; ls /mnt/aroot/usr/src | head -3'
