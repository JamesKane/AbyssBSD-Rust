cd /root/abyss && . $HOME/.cargo/env
swapon /dev/vtbd1
sysctl vm.stats.vm.v_free_count vm.swap_total
cargo xtask test --tier unit > /root/u.log 2>&1; echo "exit $?"
grep -n -B3 -A8 "^error" /root/u.log | cut -c1-300 | head -60
sysctl vm.stats.vm.v_free_count vm.stats.vm.v_pdshortfalls vm.swap_info 2>&1 | head -5; swapinfo; vmstat -m 2>/dev/null | head -3; dmesg | grep enomem | sort | uniq -c | sort -rn | head -15
