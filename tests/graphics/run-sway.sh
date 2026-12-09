#!/bin/sh
# Starts Sway on the card, with a private seat daemon, logging everything.
mkdir -p /var/run/xdg
chmod 700 /var/run/xdg
export XDG_RUNTIME_DIR=/var/run/xdg
export WLR_RENDERER=${WLR_RENDERER:-pixman}
if [ "$WLR_RENDERER" = vulkan ]; then
	# Venus (see venus/guest-mesa.sh): the Vulkan renderer draws on the
	# virtual device, and the buffers it shares with the display come from
	# the GBM of Zink, which makes them in that device's own memory.
	export VK_ICD_FILENAMES=${VK_ICD_FILENAMES:-/root/venus_icd.json}
	export MESA_LOADER_DRIVER_OVERRIDE=${MESA_LOADER_DRIVER_OVERRIDE:-zink}
fi
export WLR_NO_HARDWARE_CURSORS=${WLR_NO_HARDWARE_CURSORS:-1}
export SEATD_VTBOUND=0
export LIBSEAT_BACKEND=seatd
export WLR_DRM_DEVICES=${WLR_DRM_DEVICES:-/dev/dri/card0}
exec seatd-launch sway -d -c /root/sway.conf > /var/log/sway.log 2>&1
