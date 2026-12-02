/* SPDX-License-Identifier: BSD-2-Clause */
/* maprd FILE MiB [passes] [sparse]: writes FILE of MiB megabytes if it is not that size (with
 * `sparse`, only sets its size, and every page reads as zeros), then reads all
 * of it through a shared read-only mapping, `passes` times (default 2), checking each page holds
 * what was written. With less memory than the file, only pages the page daemon takes from the
 * mapping (the clean pages of a mapped file) make that possible; otherwise a fault fails (SIGBUS). */
#include <sys/mman.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
	if (argc < 3) { puts("maprd: a tool for the guest scripts (tests/selfhost/swap); with no arguments it does nothing"); return 0; }
	size_t len = strtoul(argv[2], NULL, 0) << 20, pg = 4096, o;
	int passes = argc > 3 ? atoi(argv[3]) : 2, sparse = argc > 4;
	unsigned char zero = 0;
	struct stat st;
	int fd = open(argv[1], O_RDWR | O_CREAT, 0644);
	if (fd < 0) { perror("open"); return 1; }
	if (fstat(fd, &st) || (size_t)st.st_size != len) {
		unsigned char buf[65536];
		if (ftruncate(fd, 0)) { perror("ftruncate"); return 1; }
		if (sparse && ftruncate(fd, len)) { perror("ftruncate"); return 1; }
		for (o = 0; !sparse && o < len; o += sizeof buf) {
			for (size_t i = 0; i < sizeof buf; i += pg) memset(buf + i, (unsigned char)(((o + i) / pg) & 0xff) ^ 0x5a, pg);
			if (write(fd, buf, sizeof buf) != (ssize_t)sizeof buf) { perror("write"); return 1; }
		}
		fsync(fd);
	}
	unsigned char *m = mmap(NULL, len, PROT_READ, MAP_SHARED, fd, 0);
	if (m == MAP_FAILED) { perror("mmap"); return 1; }
	for (int p = 0; p < passes; p++) {
		size_t bad = 0;
		for (o = 0; o < len; o += pg)
			if (m[o] != (sparse ? zero : (unsigned char)(((o / pg) & 0xff) ^ 0x5a))) bad++;
		printf("pass %d: %zu of %zu pages wrong\n", p + 1, bad, len / pg);
		if (bad) return 1;
	}
	return 0;
}
