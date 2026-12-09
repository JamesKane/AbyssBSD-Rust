#!/bin/sh
# SPDX-License-Identifier: BSD-2-Clause
# Runs the driver-independent igt-gpu-tools programs on the card, printing
# one "program[/subtest] RESULT" line for each case.

# igt wants a debugfs mounted and takes any mount at /debug for one.
mkdir -p /debug
mount | grep -q ' /debug ' || mount -t tmpfs tmpfs /debug

cd /usr/local/libexec/igt-gpu-tools || exit 1
for t in core_* drm_read drm_import_export drm_fdinfo dumb_buffer kms_addfb_basic \
	kms_getfb kms_prop_blob kms_properties syncobj_* prime_self_import \
	prime_mmap prime_mmap_kms; do
	[ -x "./$t" ] || continue
	log=/root/igt-$t.log
	case $t in
	syncobj_wait|syncobj_timeline)
		# The "interrupted" cases fail on FreeBSD itself (timer_create takes
		# SIGEV_SIGNAL | SIGEV_THREAD_ID, which is 5 there and invalid) and leave
		# igt's hook installed, so the cases after them crash: run them last.
		# (igt has no "all but" pattern: one run for each case.)
		: > "$log"; rc=0
		for sub in $("./$t" --list-subtests | grep -v -e -interrupted) $("./$t" --list-subtests | grep -e -interrupted); do
			timeout -s KILL 60 "./$t" --run-subtest "$sub" >> "$log" 2>&1
			r=$?; [ $r -ne 0 ] && [ $r -ne 77 ] && rc=$r
		done
		;;
	*)
		timeout -s KILL 180 "./$t" > "$log" 2>&1
		rc=$?
		;;
	esac
	subs=$(sed -n 's/^\(\[thread:[0-9]*\] \)\{0,1\}Subtest \([^ :]*\): \([A-Z]*\).*/\2 \3/p' "$log" | sort -u)
	if [ -n "$subs" ]; then
		echo "$subs" | while read -r sub result; do echo "$t/$sub $result"; done
		# A program that died with every subtest it reported passing.
		case $rc in 0|77|98) ;; *) echo "$subs" | grep -qE 'FAIL|CRASH|TIMEOUT' || echo "$t CRASH" ;; esac
	else
		case $rc in 0) echo "$t SUCCESS" ;; 77) echo "$t SKIP" ;; *) echo "$t FAIL" ;; esac
	fi
done
