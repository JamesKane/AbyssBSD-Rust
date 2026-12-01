#!/bin/sh
# SPDX-License-Identifier: BSD-2-Clause
# P11.2: the whole self-hosting cycle, from the host that runs the guest.
#   GUEST="ssh ... root@guest"   runs a command in the guest (stdin passes through)
#   RESTART="..."                reboots the guest and returns when it answers GUEST
# The guest runs a kernel built elsewhere (stage 1) and holds the tree in /root/abyss.
# Stage 2 is built there, installed on the guest's own ESP and root, and booted; stage 2
# builds stage 3 and runs the unit tier and `check`. Fails if any step does.
set -e
: "${GUEST:?}" "${RESTART:?}"
here=$(dirname "$0")
$GUEST "cd /root/abyss && . \$HOME/.cargo/env && cargo xtask build --arch x86_64 --release >/root/stage2.log 2>&1"
$GUEST "cd /root/abyss &&
	cp /boot/kernel/kernel /boot/kernel/kernel.stage1 && cp /boot/efi/EFI/BOOT/BOOTX64.EFI /root/BOOTX64.stage1 &&
	cp target/x86_64-unknown-none/release/kernel /boot/kernel/kernel.new && mv /boot/kernel/kernel.new /boot/kernel/kernel &&
	cp target/x86_64-unknown-uefi/release/loader-efi.efi /boot/efi/EFI/BOOT/BOOTX64.EFI && sync"
want=$($GUEST "sha256 -q /root/abyss/target/x86_64-unknown-none/release/kernel")
sh -c "$RESTART"
[ "$($GUEST 'sha256 -q /boot/kernel/kernel')" = "$want" ] || { echo "stage 2 kernel is not the installed one"; exit 1; }
$GUEST "cat > /root/stage.sh" < "$here/stage.sh"
$GUEST "sh /root/stage.sh" | tee /dev/stderr | grep -q "^soft-dependency messages" || exit 1
echo "cycle done: stage 2 booted and built stage 3"
