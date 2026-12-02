swapon /dev/vtbd1; rm -rf /root/abyss/target
cd /root/abyss && . $HOME/.cargo/env
st() { printf "%s: free %s MiB, written %s MiB, pdshortfalls %s\n" "$1" $(($(sysctl -n vm.stats.vm.v_free_count)/256)) $(iostat -I -x vtbd0 | tail -1 | awk '{print int($5/1024)}') $(sysctl -n vm.stats.vm.v_pdshortfalls); }
st start
for step in "build --arch all" "test --tier unit" "check"; do
	/usr/bin/time -h cargo xtask $step > /root/heavy.log 2>&1; echo "cargo xtask $step: exit $?"; tail -1 /root/heavy.log
	[ "$step" = "test --tier unit" ] && echo "  test groups ok $(grep -c '^test result: ok' /root/heavy.log), failed $(grep -c '^test result: FAILED' /root/heavy.log)"
	grep -E '^error|panicked at|SIG[A-Z]+' /root/heavy.log | head -5
	st "after $step"; du -sh target
done
/usr/bin/time -h sync; df -h / | tail -1
echo "dmesg bad lines: $(dmesg | grep -cE 'panic|exited on signal|signal frame')"; echo "soft-dependency messages: $(dmesg | grep -c 'soft dependencies left')"
