# sound(4) with snd_dummy, through FreeBSD's own tools: the device nodes, /dev/sndstat, sndctl
# (text, verbose, an unknown option, help) and mixer (the listing, the long forms, setting a
# control, and its errors). snd_dummy is loaded for the scenario and unloaded at its end.
n() {
	stat -f '%Sp %Su:%Sg %N' "$@"
}
kldload snd_dummy
echo "(kldload $?)"
sleep 1
n /dev/dsp0 /dev/mixer0 /dev/dsp.dummy /dev/sndstat
echo ---
cat /dev/sndstat
echo ---
show sndctl
show sndctl -v
sndctl -j 2>&1
echo "(exit $?)"
sndctl -h 2>&1
echo ---
show mixer
mixer -s 2>&1
mixer -f /dev/mixer0 2>&1
mixer -o 2>&1
mixer vol=0.5 2>&1
mixer 2>&1
mixer vol=-0.1 2>&1
mixer 2>&1
mixer =vol 2>&1
mixer nosuch=0.5 2>&1
echo "(exit $?)"
mixer -d 99 2>&1
echo "(exit $?)"
mixer 2>&1
kldunload snd_dummy
echo "(kldunload $?)"
cat /dev/sndstat
