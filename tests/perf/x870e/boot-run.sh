#!/bin/sh
# SPDX-License-Identifier: BSD-2-Clause
# The `boot` component on the X870E, on stock FreeBSD 15.1 or on AbyssBSD
# (docs/PERFORMANCE.md §4): the on-machine half of `perf-x870e.sh WORKDIR N
# boot`. The machine has no serial console to time a boot on, so this reads
# the boot that just happened (ubench's `boot` suite: kernel start and
# init's start to the first getty, which prints `login:`). Each side boots
# its own installed root, both with DHCP and sshd in rc.conf (stock's adds
# the keymap and the re(4) module it needs for the NIC). Neither side has
# the clock pin: stock cannot be pinned before it boots, so both run as the
# firmware and the kernel leave the clocks.
#
# Run it right after the boot. The inputs are in /root/perf: ubench-boot.
set -eu
ident=$(sysctl -n kern.ident)
case $ident in
ABYSSBSD) side=abyss ;;
GENERIC)
	side=freebsd
	if sysctl -n debug.witness.watch >/dev/null 2>&1; then
		echo "boot-run: $ident has WITNESS" >&2; exit 1
	fi ;;
*) echo "boot-run: kernel $ident is neither AbyssBSD nor stock FreeBSD" >&2; exit 1 ;;
esac
# Only a boot that is minutes old: the getty of a long-running system can
# have been restarted, and the boot would not be this one.
up=$(sysctl -n kern.boottime | sed 's/.*sec = \([0-9]*\),.*/\1/')
age=$(( $(date +%s) - up ))
[ $age -lt 900 ] || { echo "boot-run: the machine booted $age s ago, not just now" >&2; exit 1; }
echo "kbench env side=$side ident=$ident $(uname -r)"
echo "kbench env boot age=$age s freq=$(sysctl -n dev.cpu.0.freq 2>/dev/null || echo none)"
echo "kbench class all 0"
/root/perf/ubench-boot boot
