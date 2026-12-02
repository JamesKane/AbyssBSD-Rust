# watch.sh SECONDS: after SECONDS, if a guest is up, NMI it on every CPU (a hang report in serial-m.log)
sleep $1
vm=$(ps -axwwo command | grep -o "bhyve: abyss-[0-9]*" | grep -v build | head -1 | cut -d" " -f2)
[ -n "$vm" ] && for c in 0 1 2 3 4 5 6 7; do doas bhyvectl --vm=$vm --cpu=$c --inject-nmi; done
