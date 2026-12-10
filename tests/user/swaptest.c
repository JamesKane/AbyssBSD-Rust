/* SPDX-License-Identifier: BSD-2-Clause */
/* swaptest MiB [passes [kind]]: fills MiB megabytes of memory (kind: anon, the default; shm, a POSIX shared
 * memory object mapped; shmio, the same object written and read with pwrite and pread; sysv, a System V
 * segment attached) with a pattern that names each page,
 * then reads all of it back `passes` times (default 2), checking each page, writing a new pattern to
 * one page in three as it goes (so that some pages leave memory as they came back from swap and some
 * written since), and then checks pages at random, writing some of those too. With less memory than
 * that, only swap makes it possible; without swap the process is killed or a fault fails. */
#include <sys/mman.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <fcntl.h>
#include <unistd.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const size_t pg = 4096;

/* Page n, written anew for the g-th time: its number, and a byte of both all over. */
static unsigned char fill_of(unsigned long n, unsigned char g) { return (unsigned char)(n * 7 + g * 13 + 1); }

static void put(unsigned char *at, unsigned long n, unsigned char g) {
	memset(at, fill_of(n, g), pg);
	memcpy(at, &n, sizeof n);
}

static int use_io;
static int io_fd;
static void put_at(unsigned char *base, size_t o, unsigned long n, unsigned char g) {
	if (!use_io) { put(base + o, n, g); return; }
	unsigned char b[4096];
	put(b, n, g);
	if (pwrite(io_fd, b, pg, o) != (ssize_t)pg) { perror("pwrite"); exit(1); }
}
static int wrong_at(unsigned char *base, size_t o, unsigned long n, unsigned char g);
static int wrong(const unsigned char *at, unsigned long n, unsigned char g) {
	unsigned long got;
	memcpy(&got, at, sizeof got);
	return got != n || at[100] != fill_of(n, g) || at[pg - 1] != fill_of(n, g);
}

static int wrong_at(unsigned char *base, size_t o, unsigned long n, unsigned char g) {
	if (!use_io) return wrong(base + o, n, g);
	unsigned char b[4096];
	if (pread(io_fd, b, pg, o) != (ssize_t)pg) { perror("pread"); exit(1); }
	return wrong(b, n, g);
}

int main(int argc, char **argv) {
	if (argc < 2) { puts("swaptest: a tool for the guest scripts (tests/selfhost/swap); with no arguments it does nothing"); return 0; }
	size_t len = strtoul(argv[1], NULL, 0) << 20, o;
	int passes = argc > 2 ? atoi(argv[2]) : 2;
	const char *kind = argc > 3 ? argv[3] : "anon";
	unsigned char *m;
	int fd = -1;
	if (strcmp(kind, "anon") == 0) {
		m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	} else if (strcmp(kind, "sysv") == 0) {
		int id = shmget(IPC_PRIVATE, len, IPC_CREAT | 0600);
		if (id < 0) { perror("shmget"); return 1; }
		m = shmat(id, NULL, 0);
		shmctl(id, IPC_RMID, NULL);
		if (m == (void *)-1) { perror("shmat"); return 1; }
	} else {
		fd = shm_open(SHM_ANON, O_RDWR, 0600);
		if (fd < 0 || ftruncate(fd, len) != 0) { perror("shm_open"); return 1; }
		m = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	}
	if (m == MAP_FAILED) { perror("mmap"); return 1; }
	use_io = strcmp(kind, "shmio") == 0;
	io_fd = fd;
	unsigned char *gen = calloc(len / pg, 1);	/* How often each page was written anew. */
	if (gen == NULL) { perror("calloc"); return 1; }
	for (o = 0; o < len; o += pg)
		put_at(m, o, o / pg, 0);
	for (int p = 0; p < passes; p++) {
		size_t bad = 0;
		for (o = 0; o < len; o += pg) {
			unsigned long n = o / pg;
			bad += wrong_at(m, o, n, gen[n]);
			if ((n + p) % 3 == 0)
				put_at(m, o, n, ++gen[n]);
		}
		printf("pass %d: %zu of %zu pages wrong\n", p + 1, bad, len / pg);
		if (bad) return 1;
	}
	size_t bad = 0, looks = len / pg / 2;
	unsigned long x = 12345;
	for (size_t i = 0; i < looks; i++) {
		x = x * 6364136223846793005UL + 1442695040888963407UL;
		unsigned long n = (x >> 16) % (len / pg);
		bad += wrong_at(m, n * pg, n, gen[n]);
		if ((x & 0x300) == 0)
			put_at(m, n * pg, n, ++gen[n]);
	}
	for (o = 0; o < len; o += pg)
		bad += wrong_at(m, o, o / pg, gen[o / pg]);
	printf("random and last: %zu of %zu looks wrong\n", bad, looks + len / pg);
	if (bad) return 1;
	return 0;
}
