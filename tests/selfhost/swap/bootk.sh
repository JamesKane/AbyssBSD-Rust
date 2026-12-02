#!/bin/sh
# bootk.sh KERNEL: puts KERNEL in my guest and reboots the guest into it.
cd $HOME/abyss/p11-vm || exit 1
mine() { ps -axo command | grep -E "[b]hyve: abyss-[0-9]+" | grep -qv build-16; }
if mine; then
	cat "$1" | ./g "cat > /boot/kernel/kernel.new && mv /boot/kernel/kernel.new /boot/kernel/kernel && sync" || exit 1
	timeout 60 ./g "shutdown -r now" > /dev/null 2>&1
	n=0; while mine && [ $n -lt 120 ]; do n=$((n+1)); timeout 3 tail -f /dev/null; done
	mine && { echo "guest did not stop"; exit 1; }
else echo "no guest running"; exit 1; fi
P=$(cat run.pid); pkill -P $P 2>/dev/null; kill $P 2>/dev/null
./start.sh || { echo "no login prompt"; tail -15 serial.log | cut -c1-200; exit 1; }
ip=$(grep -a "bound to" serial.log | tail -1 | cut -d" " -f3); sed -i "" -E "s/root@10\.77\.0\.[0-9]+/root@$ip/" g
got=$(./g "sha256 -q /boot/kernel/kernel" 2>/dev/null); [ "$got" = "$(sha256 -q "$1")" ] && echo "booted $(basename $(dirname $1))/$(basename $1) ${got%${got#????????????}}" || { echo "wrong kernel"; exit 1; }
