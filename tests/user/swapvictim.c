/* SPDX-License-Identifier: BSD-2-Clause */
/* swapvictim MiB seconds: holds MiB megabytes of anonymous memory with a pattern that names each page, and
 * checks all of it once a second for `seconds` seconds, as a long-lived process whose pages the page daemon
 * may take to swap while something else needs memory. Prints the first page found wrong and what it holds. */
#include <sys/mman.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
	if (argc < 3) { puts("swapvictim: a tool for the guest scripts (tests/selfhost/swap); with no arguments it does nothing"); return 0; }
	size_t len = strtoul(argv[1], NULL, 0) << 20, pg = 4096, o;
	int secs = atoi(argv[2]);
	unsigned char *m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	if (m == MAP_FAILED) { perror("mmap"); return 1; }
	for (o = 0; o < len; o += pg) {
		unsigned long n = o / pg;
		memset(m + o, (unsigned char)(n * 7 + 1), pg);
		memcpy(m + o, &n, sizeof n);
	}
	for (int t = 0; t < secs; t++) {
		size_t bad = 0, first = 0;
		for (o = 0; o < len; o += pg) {
			unsigned long n = o / pg, got;
			memcpy(&got, m + o, sizeof got);
			if (got != n || m[o + 100] != (unsigned char)(n * 7 + 1)) { if (!bad) first = n; bad++; }
		}
		if (bad) { printf("victim: second %d: %zu pages wrong, first %zu holds %02x\n", t, bad, first, m[first * pg + 100]); return 1; }
		sleep(1);
	}
	printf("victim: all right\n");
	return 0;
}
