/* SPDX-License-Identifier: BSD-2-Clause */
/* sendrace: the pages `sendfile` lends to a socket, and the pages the page cache copies from
 * and to, are changed underneath at the same time: by `pwrite`, by stores through a shared
 * mapping, and (a second file) by truncation while it is read, written, mapped and sent. The kernel
 * must come through it, every byte a receiver sees must be one that the file held at that
 * offset at some time (one of the two patterns), and the counts must add up.
 * The parties are processes that share the files, the mapping and the counters. */
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <errno.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define SIZE (2u << 20)
#define ROUNDS 24
#define N 6

static int fd, tfd, sv[2], sv2[2];
static unsigned char *map;
static struct shared {
	atomic_int done;
	atomic_ullong sent, got, bad, cut_sent;
} *sh;
#define done (sh->done)
#define sent (sh->sent)
#define got (sh->got)
#define bad (sh->bad)
#define cut_sent (sh->cut_sent)

static unsigned char a_at(size_t o) { return (unsigned char)(o % 251); }
static unsigned char b_at(size_t o) { return (unsigned char)(a_at(o) ^ 0xff); }

static void fill(unsigned char *p, size_t off, size_t n, int b) {
	for (size_t i = 0; i < n; i++) p[i] = b ? b_at(off + i) : a_at(off + i);
}

static void *writer(void *arg) {
	unsigned char buf[8192];
	unsigned seed = 1;
	(void)arg;
	for (int b = 1; !done; b ^= 1) {
		for (size_t off = 0; off < SIZE && !done; off += sizeof buf) {
			fill(buf, off, sizeof buf, (rand_r(&seed) & 1) ^ b);
			if (pwrite(fd, buf, sizeof buf, (off_t)off) != (ssize_t)sizeof buf) { bad++; return NULL; }
		}
	}
	return NULL;
}

static void *storer(void *arg) {
	(void)arg;
	for (int b = 0; !done; b ^= 1) {
		for (size_t off = 0; off < SIZE && !done; off += 4096) {
			fill(map + off, off, 4096, b);
			if ((off & 0xffff) == 0) msync(map + off, 4096, MS_ASYNC);
		}
	}
	return NULL;
}

static void *receiver(void *arg) {
	static unsigned char buf[65536];
	size_t off = 0;
	(void)arg;
	for (;;) {
		ssize_t n = read(sv[1], buf, sizeof buf);
		if (n <= 0) break;
		for (ssize_t i = 0; i < n; i++, off++) {
			size_t o = off % SIZE;
			if (buf[i] != a_at(o) && buf[i] != b_at(o)) bad++;
		}
		got += (unsigned long long)n;
	}
	return NULL;
}

/* Takes what the sender sends of the second file, whatever it is. */
static void *drain(void *arg) {
	static unsigned char buf[65536];
	(void)arg;
	while (read(sv2[1], buf, sizeof buf) > 0)
		;
	return NULL;
}

static sigjmp_buf past_end;
static volatile sig_atomic_t in_touch;
static void bus(int sig) { (void)sig; if (in_touch) siglongjmp(past_end, 1); _exit(9); }

/* The second file: cut to nothing and grown again while it is written, read, and touched
 * through a mapping (a touch past the end is a SIGBUS, taken and stepped over). */
static void *cutter(void *arg) {
	(void)arg;
	while (!done) {
		if (ftruncate(tfd, 0) != 0 || ftruncate(tfd, 1 << 20) != 0) { bad++; break; }
		usleep(500);
	}
	return NULL;
}

static void *toucher(void *arg) {
	unsigned char buf[4096];
	volatile unsigned char *m = mmap(NULL, 1 << 20, PROT_READ | PROT_WRITE, MAP_SHARED, tfd, 0);
	(void)arg;
	if (m == MAP_FAILED) { bad++; return NULL; }
	for (size_t off = 0; !done; off = (off + 4096) % (1 << 20)) {
		memset(buf, 0x5a, sizeof buf);
		(void)pwrite(tfd, buf, sizeof buf, (off_t)off);
		(void)pread(tfd, buf, sizeof buf, (off_t)((off * 7) % (1 << 20)));
		in_touch = 1;
		if (sigsetjmp(past_end, 1) == 0) m[off] = (unsigned char)(m[off] + 1);
		in_touch = 0;
	}
	munmap((void *)m, 1 << 20);
	return NULL;
}

int main(void) {
	char path[] = "/tmp/sendrace.XXXXXX", tpath[] = "/tmp/sendrace.XXXXXX";
	static unsigned char buf[65536];
	void *(*party[N])(void *) = { receiver, drain, writer, storer, cutter, toucher };
	pid_t pid[N];
	struct sigaction sa;

	memset(&sa, 0, sizeof sa);
	sa.sa_handler = bus;
	sigaction(SIGBUS, &sa, NULL);
	sigaction(SIGSEGV, &sa, NULL);
	if ((fd = mkstemp(path)) < 0 || (tfd = mkstemp(tpath)) < 0) { perror("mkstemp"); return 1; }
	unlink(path);
	unlink(tpath);
	for (size_t off = 0; off < SIZE; off += sizeof buf) {
		fill(buf, off, sizeof buf, 0);
		if (write(fd, buf, sizeof buf) != (ssize_t)sizeof buf) { perror("write"); return 1; }
	}
	map = mmap(NULL, SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (map == MAP_FAILED) { perror("mmap"); return 1; }
	if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0 || socketpair(AF_UNIX, SOCK_STREAM, 0, sv2) != 0) {
		perror("socketpair");
		return 1;
	}
	/* A receiver that died is an error from sendfile, not a signal. */
	signal(SIGPIPE, SIG_IGN);
	sh = mmap(NULL, sizeof *sh, PROT_READ | PROT_WRITE, MAP_ANON | MAP_SHARED, -1, 0);
	if (sh == MAP_FAILED) { perror("mmap"); return 1; }
	for (int i = 0; i < N; i++) {
		if ((pid[i] = fork()) < 0) { perror("fork"); done = 1; return 1; }
		if (pid[i] == 0) {
			/* Each keeps only its own end, so that a party that dies is seen; and
			 * none outlives a parent that was killed. */
			alarm(600);
			close(sv[0]);
			close(sv2[0]);
			if (i != 0) close(sv[1]);
			if (i != 1) close(sv2[1]);
			party[i](NULL);
			_exit(0);
		}
	}
	close(sv[1]);
	close(sv2[1]);
	for (int r = 0; r < ROUNDS; r++) {
		off_t off = 0;
		while (off < (off_t)SIZE) {
			off_t n = 0;
			if (sendfile(fd, sv[0], off, SIZE - (size_t)off, NULL, &n, 0) != 0 && n == 0) {
				perror("sendfile");
				done = 1;
				return 1;
			}
			off += n;
			sent += (unsigned long long)n;
			/* And the file that is being cut, for as much as is there. */
			if ((off & 0x3ffff) == 0) {
				off_t m = 0;
				/* Short, or nothing, when the cut came first; never an error. */
				if (sendfile(tfd, sv2[0], 0, 1 << 18, NULL, &m, 0) != 0 && errno != EINTR && errno != EAGAIN) {
					perror("sendfile of the file being cut");
					bad++;
				}
				cut_sent += (unsigned long long)m;
			}
		}
	}
	done = 1;
	close(sv[0]);
	close(sv2[0]);
	for (int i = 0; i < N; i++) {
		int st;
		if (waitpid(pid[i], &st, 0) != pid[i] || !WIFEXITED(st) || WEXITSTATUS(st) != 0) bad++;
	}
	if (bad || sent != got || sent != (unsigned long long)ROUNDS * SIZE || cut_sent == 0) {
		printf("sendrace: sent %llu, received %llu, %llu wrong\n", (unsigned long long)sent,
		    (unsigned long long)got, (unsigned long long)bad);
		return 1;
	}
	/* What is left in the file is one pattern or the other at every offset. */
	for (size_t off = 0; off < SIZE; off += sizeof buf) {
		if (pread(fd, buf, sizeof buf, (off_t)off) != (ssize_t)sizeof buf) { perror("pread"); return 1; }
		for (size_t i = 0; i < sizeof buf; i++)
			if (buf[i] != a_at(off + i) && buf[i] != b_at(off + i)) {
				printf("sendrace: the file at %zu holds %#x\n", off + i, buf[i]);
				return 1;
			}
	}
	printf("sendrace: ok (%llu bytes, and %llu of the file being cut)\n", (unsigned long long)sent,
	    (unsigned long long)cut_sent);
	return 0;
}
