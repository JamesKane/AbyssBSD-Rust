# memtest.sh KERNEL MEM CMD...: boots the guest with KERNEL and MEM, runs CMD in it, stops it.
cd ~/abyss/p11-vm || exit 1
exec 3<&0 0</dev/null
K=$1; M=$2; shift 2
newip() { ip=$(grep -a "bound to" $1 | tail -1 | cut -d" " -f3); sed -i "" -E "s/root@10\.77\.0\.[0-9]+/root@$ip/" g; }
stopg() { timeout 20 ./g "shutdown -p now" >/dev/null 2>&1; k=0; while ps -axo command | grep -E "[b]hyve: abyss-[0-9]+" | grep -qv build-16 && [ $k -lt 90 ]; do k=$((k+1)); timeout 3 tail -f /dev/null; done; P=$(cat run.pid); pkill -P $P; kill $P; }
sed "s/--mem 16G/--mem $M/; s#serial.log#serial-m.log#g" start.sh > start-m.sh; chmod +x start-m.sh
./start.sh >/dev/null || exit 1; newip serial.log
[ "$(./g "sha256 -q /boot/kernel/kernel")" = "$(sha256 -q $K)" ] || ./bootk.sh $HOME/abyss/p11-vm/$K || exit 1
newip serial.log; stopg
./start-m.sh >/dev/null || exit 1; newip serial-m.log
echo "== $K, $M: $(./g "sysctl -n hw.physmem | awk '{print int(\$1/1048576)}'") MiB"
timeout ${T:-400} ./g "$@" <&3
echo "panics $(grep -a -c '^panic' serial-m.log)"
stopg
