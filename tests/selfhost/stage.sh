#!/bin/sh
# SPDX-License-Identifier: BSD-2-Clause
# Runs inside an AbyssBSD guest holding the tree in /root/abyss, with rustup's
# toolchain: builds the loader and kernel (stage N+1), runs the unit tier and
# `check` with them as the build's tools' host, and compares what it built to
# the stage before's (`stage-prev` in /root). Part of cycle.sh (P11.2).
cd /root/abyss && . "$HOME/.cargo/env" || exit 1
K=target/x86_64-unknown-none/release/kernel
L=target/x86_64-unknown-uefi/release/loader-efi.efi
cp $K /root/kernel.prev; cp $L /root/loader.prev
rm -rf target/x86_64-unknown-none/release target/x86_64-unknown-uefi/release
for step in "build --arch x86_64 --release" "test --tier unit" "check"; do
	/usr/bin/time -h cargo xtask $step > /root/stage.log 2>&1; rc=$?
	echo "cargo xtask $step: exit $rc"; tail -1 /root/stage.log
	[ "$step" = "test --tier unit" ] && echo "  test groups ok $(grep -c '^test result: ok' /root/stage.log), failed $(grep -c '^test result: FAILED' /root/stage.log)"
	grep -E '^error|panicked at|SIG[A-Z]+' /root/stage.log | head -5
	[ $rc -eq 0 ] || { echo "stage failed"; exit 1; }
done
echo "kernel: previous $(sha256 -q /root/kernel.prev), now $(sha256 -q $K)"
echo "loader: previous $(sha256 -q /root/loader.prev), now $(sha256 -q $L)"
echo "dmesg bad lines: $(dmesg | grep -cE 'panic|exited on signal|signal frame')"
echo "soft-dependency messages: $(dmesg | grep -c 'soft dependencies left')"
