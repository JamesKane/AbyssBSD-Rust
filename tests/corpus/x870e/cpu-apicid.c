// SPDX-License-Identifier: BSD-2-Clause
/* For each CPU: bind to it and print its x2APIC ID and the SMT shift
 * (CPUID leaf 0xB), so the core is id >> shift. */
#include <sys/param.h>
#include <sys/cpuset.h>
#include <cpuid.h>
#include <stdio.h>
#include <unistd.h>
int main(void) {
	long n = sysconf(_SC_NPROCESSORS_ONLN);
	for (int c = 0; c < n; c++) {
		cpuset_t s; unsigned a, b, cc, d;
		CPU_ZERO(&s); CPU_SET(c, &s);
		if (cpuset_setaffinity(CPU_LEVEL_WHICH, CPU_WHICH_PID, -1, sizeof(s), &s)) { perror("bind"); return 1; }
		usleep(1000);
		__cpuid_count(0xb, 0, a, b, cc, d);
		printf("cpu %2d apic %2u core %2u thread %u\n", c, d, d >> (a & 31), d & ((1u << (a & 31)) - 1));
	}
	return 0;
}
