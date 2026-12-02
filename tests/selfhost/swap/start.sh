#!/bin/sh
# Starts the self-hosting guest and waits for its login prompt.
cd $HOME/abyss/src-p11 || exit 1
: > $HOME/abyss/p11-vm/serial.log
nohup sh -c "tail -f /dev/null | PATH=\$HOME/.cargo/bin:\$PATH cargo xtask run --arch x86_64 --release --vmm bhyve --net --smp 8 --mem 16G --disk \$HOME/abyss/p11-vm/disk.img --extra-disk \$HOME/abyss/p11-vm/swap.img" > $HOME/abyss/p11-vm/serial.log 2>&1 < /dev/null &
echo $! > $HOME/abyss/p11-vm/run.pid
for i in $(seq 80); do grep -aq "login:" $HOME/abyss/p11-vm/serial.log && exit 0; timeout 3 tail -f /dev/null; done
exit 1
