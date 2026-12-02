/* SPDX-License-Identifier: BSD-2-Clause */
/* swaptest MiB [passes]: fills MiB megabytes of anonymous memory with a pattern that names each page,
 * then reads all of it back `passes` times (default 2), checking each page. With less memory than that,
 * only swap makes it possible; without swap the process is killed or a fault fails. */
#include <sys/mman.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv) {
	if (argc < 2) { puts("swaptest: a tool for the guest scripts (tests/selfhost/swap); with no arguments it does nothing"); return 0; }
	size_t len = strtoul(argv[1], NULL, 0) << 20, pg = 4096, o;
	int passes = argc > 2 ? atoi(argv[2]) : 2;
	unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	if (m == MAP_FAILED) { perror("mmap"); return 1; }
	for (o = 0; o < len; o += pg) {
		unsigned long n = o / pg;
		memset(m + o, (unsigned char)(n * 7 + 1), pg);
		memcpy(m + o, &n, sizeof n);
	}
	for (int p = 0; p < passes; p++) {
		size_t bad = 0;
		for (o = 0; o < len; o += pg) {
			unsigned long n = o / pg, got;
			memcpy(&got, m + o, sizeof got);
			if (got != n || m[o + 100] != (unsigned char)(n * 7 + 1) || m[o + pg - 1] != (unsigned char)(n * 7 + 1)) bad++;
		}
		printf("pass %d: %zu of %zu pages wrong\n", p + 1, bad, len / pg);
		if (bad) return 1;
	}
	return 0;
}
