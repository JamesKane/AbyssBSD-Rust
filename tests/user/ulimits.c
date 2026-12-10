/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * ulimits: the per-user limits on socket buffers (RLIMIT_SBSIZE), pipe buffers (RLIMIT_PIPEBUF)
 * and shared umtx regions (RLIMIT_UMTXP), held for a user that is not the superuser. A socket
 * is made with its buffers counted (ENOBUFS when they would pass the limit), SO_RCVBUF may
 * raise the count only as far as the limit, and closing gives it back. A pipe's two buffers
 * (a first of 16 KiB, then a page) are counted when it is made, the first falling back to a
 * page when the limit is short; a write that would grow one past the limit goes on with the
 * buffer it has; a limit of 0 means none. A second UMTX_SHM_CREAT past the limit is ENOMEM,
 * and destroying the first gives it back. getrlimitusage reads each count.
 *
 * Exits 0 on success; prints what failed otherwise.
 */

#include <sys/param.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/umtx.h>
#include <sys/wait.h>

#include <netinet/in.h>

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int failed;

#define	CHECK(cond, ...) do {						\
	if (!(cond)) {							\
		printf("ulimits: line %d: %s: ", __LINE__, #cond);	\
		printf(__VA_ARGS__);					\
		printf("\n");						\
		failed = 1;						\
	}								\
} while (0)

static long
usage(int which)
{
	rlim_t u = 0;

	if (getrlimitusage(which, 0, &u) != 0)
		printf("ulimits: getrlimitusage %d: %s\n", which, strerror(errno));
	return ((long)u);
}

static void
setl(int which, rlim_t v)
{
	struct rlimit rl;

	rl.rlim_cur = rl.rlim_max = v;
	if (setrlimit(which, &rl) != 0)
		printf("ulimits: setrlimit %d: %s\n", which, strerror(errno));
}

static void
sockets(void)
{
	int s0, s1, v, pair[2];

	setl(RLIMIT_SBSIZE, 100000);
	s0 = socket(AF_INET, SOCK_DGRAM, 0);
	CHECK(s0 >= 0, "first socket: %s", strerror(errno));
	CHECK(usage(RLIMIT_SBSIZE) == 51296, "one UDP socket's buffers: %ld", usage(RLIMIT_SBSIZE));
	s1 = socket(AF_INET, SOCK_DGRAM, 0);
	CHECK(s1 == -1 && errno == ENOBUFS, "second socket: %d %s", s1, strerror(errno));
	CHECK(usage(RLIMIT_SBSIZE) == 51296, "after the refusal: %ld", usage(RLIMIT_SBSIZE));
	v = 1 << 20;
	CHECK(setsockopt(s0, SOL_SOCKET, SO_RCVBUF, &v, sizeof(v)) == -1 && errno == ENOBUFS,
	    "SO_RCVBUF 1M: %s", strerror(errno));
	v = 60000;
	CHECK(setsockopt(s0, SOL_SOCKET, SO_RCVBUF, &v, sizeof(v)) == 0, "SO_RCVBUF 60000: %s",
	    strerror(errno));
	CHECK(usage(RLIMIT_SBSIZE) == 69216, "after SO_RCVBUF: %ld", usage(RLIMIT_SBSIZE));
	close(s0);
	CHECK(usage(RLIMIT_SBSIZE) == 0, "after close: %ld", usage(RLIMIT_SBSIZE));
	/* A stream pair of unix sockets wants 64 KiB a side and more than the limit. */
	CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == -1 && errno == ENOBUFS, "socketpair: %s",
	    strerror(errno));
	CHECK(usage(RLIMIT_SBSIZE) == 0, "after the refused pair: %ld", usage(RLIMIT_SBSIZE));
}

static void
pipes(void)
{
	static char big[20000];
	int fds[2];

	setl(RLIMIT_PIPEBUF, 8192);
	CHECK(pipe(fds) == 0, "pipe under 8192: %s", strerror(errno));
	CHECK(usage(RLIMIT_PIPEBUF) == 8192, "two pages: %ld", usage(RLIMIT_PIPEBUF));
	fcntl(fds[1], F_SETFL, O_NONBLOCK);
	CHECK(write(fds[1], big, 5000) == 4096, "a write of 5000 into a page");
	CHECK(write(fds[1], big, 20000) == -1 && errno == EAGAIN, "a write that cannot grow it: %s",
	    strerror(errno));
	CHECK(usage(RLIMIT_PIPEBUF) == 8192, "still two pages: %ld", usage(RLIMIT_PIPEBUF));
	close(fds[0]);
	close(fds[1]);
	CHECK(usage(RLIMIT_PIPEBUF) == 0, "closed: %ld", usage(RLIMIT_PIPEBUF));
	setl(RLIMIT_PIPEBUF, 4096);
	CHECK(pipe(fds) == -1 && errno == ENOMEM, "pipe under 4096: %s", strerror(errno));
	CHECK(usage(RLIMIT_PIPEBUF) == 0, "after the refused pipe: %ld", usage(RLIMIT_PIPEBUF));
	setl(RLIMIT_PIPEBUF, 0);
	CHECK(pipe(fds) == 0, "pipe with no limit: %s", strerror(errno));
}

static void
umtx(void)
{
	long pg = getpagesize();
	char *p;
	int fd;

	setl(RLIMIT_UMTXP, 1);
	p = mmap(NULL, 4 * pg, PROT_READ | PROT_WRITE, MAP_ANON | MAP_SHARED, -1, 0);
	memset(p, 0, 4 * pg);
	fd = _umtx_op(NULL, UMTX_OP_SHM, UMTX_SHM_CREAT, p, NULL);
	CHECK(fd >= 0, "first region: %s", strerror(errno));
	CHECK(usage(RLIMIT_UMTXP) == 1, "one region: %ld", usage(RLIMIT_UMTXP));
	fd = _umtx_op(NULL, UMTX_OP_SHM, UMTX_SHM_CREAT, p + pg, NULL);
	CHECK(fd == -1 && errno == ENOMEM, "second region: %d %s", fd, strerror(errno));
	CHECK(_umtx_op(NULL, UMTX_OP_SHM, UMTX_SHM_DESTROY, p, NULL) == 0, "destroy: %s",
	    strerror(errno));
	CHECK(usage(RLIMIT_UMTXP) == 0, "after destroy: %ld", usage(RLIMIT_UMTXP));
}

int
main(void)
{
	int status;
	pid_t c;

	fflush(stdout);
	c = fork();
	if (c == 0) {
		if (setuid(65534) != 0) {
			printf("ulimits: setuid: %s\n", strerror(errno));
			_exit(1);
		}
		sockets();
		pipes();
		umtx();
		fflush(stdout);
		_exit(failed);
	}
	if (waitpid(c, &status, 0) != c || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
		printf("ulimits: the limited user: status %#x\n", status);
		return (1);
	}
	printf("ulimits: ok\n");
	return (0);
}
