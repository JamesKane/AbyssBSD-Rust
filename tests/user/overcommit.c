/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * overcommit: swap reservation. vm.swap_reserved counts what private writable memory may need
 * on swap: an anonymous mapping costs its size as soon as it is made, read-only or not (the
 * maximum rights count), shared anonymous memory too, and munmap gives it back. A fork's
 * child is charged for its own copy. With vm.overcommit bit 1 set, a user (not the superuser)
 * is held to RLIMIT_SWAP; FreeBSD 15.1 keeps the user's reservation in pages and compares it
 * with the limit as given, so the limit here is in pages. mmap says EINVAL when the
 * reservation is refused, and getrlimitusage(RLIMIT_SWAP) reads the pages.
 *
 * Exits 0 on success; prints what failed otherwise.
 */

#include <sys/param.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/sysctl.h>
#include <sys/wait.h>

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define	MIB	(1024L * 1024)

static int failed;

#define	CHECK(cond, ...) do {						\
	if (!(cond)) {							\
		printf("overcommit: line %d: %s: ", __LINE__, #cond);	\
		printf(__VA_ARGS__);					\
		printf("\n");						\
		failed = 1;						\
	}								\
} while (0)

static long
reserved(void)
{
	uint64_t v = 0;
	size_t len = sizeof(v);

	if (sysctlbyname("vm.swap_reserved", &v, &len, NULL, 0) != 0)
		printf("overcommit: swap_reserved: %s\n", strerror(errno));
	return ((long)v);
}

static int
overcommit(int v)
{
	int old = -1;
	size_t len = sizeof(old);

	if (sysctlbyname("vm.overcommit", &old, &len, &v, sizeof(v)) != 0)
		printf("overcommit: set: %s\n", strerror(errno));
	return (old);
}

/* Whether `got` is `want` bytes more than `base`, give or take a few pages. */
static int
about(long got, long base, long want)
{
	long d = got - base - want;

	return (d > -65536 && d < 65536);
}

static void
as_a_user(void)
{
	struct rlimit rl;
	rlim_t usage = 0;
	void *p, *q;

	if (setuid(65534) != 0) {
		printf("overcommit: setuid: %s\n", strerror(errno));
		_exit(1);
	}
	rl.rlim_cur = rl.rlim_max = 1000;
	if (setrlimit(RLIMIT_SWAP, &rl) != 0) {
		printf("overcommit: setrlimit: %s\n", strerror(errno));
		_exit(1);
	}
	p = mmap(NULL, 16 * MIB, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	CHECK(p == MAP_FAILED && errno == EINVAL, "16 MiB over a limit of 1000 pages: %s",
	    p == MAP_FAILED ? strerror(errno) : "mapped");
	p = mmap(NULL, 2 * MIB, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	CHECK(p != MAP_FAILED, "2 MiB (512 pages): %s", strerror(errno));
	q = mmap(NULL, 2 * MIB, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	CHECK(q == MAP_FAILED && errno == EINVAL, "a second 2 MiB (1024 pages): %s",
	    q == MAP_FAILED ? strerror(errno) : "mapped");
	CHECK(getrlimitusage(RLIMIT_SWAP, 0, &usage) == 0 && usage == 512, "usage %ld",
	    (long)usage);
	if (p != MAP_FAILED)
		munmap(p, 2 * MIB);
	usage = 1;
	CHECK(getrlimitusage(RLIMIT_SWAP, 0, &usage) == 0 && usage == 0, "usage after munmap %ld",
	    (long)usage);
	fflush(stdout);
	_exit(failed);
}

int
main(void)
{
	long base, before;
	char *p;
	int old, status;
	pid_t c;

	base = reserved();
	p = mmap(NULL, 16 * MIB, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	CHECK(about(reserved(), base, 16 * MIB), "rw 16M: %ld", reserved() - base);
	munmap(p, 16 * MIB);
	CHECK(about(reserved(), base, 0), "after munmap: %ld", reserved() - base);
	p = mmap(NULL, 16 * MIB, PROT_READ, MAP_ANON | MAP_PRIVATE, -1, 0);
	CHECK(about(reserved(), base, 16 * MIB), "ro 16M: %ld", reserved() - base);
	mprotect(p, 16 * MIB, PROT_READ | PROT_WRITE);
	CHECK(about(reserved(), base, 16 * MIB), "after mprotect: %ld", reserved() - base);
	munmap(p, 16 * MIB);
	CHECK(about(reserved(), base, 0), "unmapped: %ld", reserved() - base);
	p = mmap(NULL, 16 * MIB, PROT_READ | PROT_WRITE, MAP_ANON | MAP_SHARED, -1, 0);
	CHECK(about(reserved(), base, 16 * MIB), "shared 16M: %ld", reserved() - base);
	munmap(p, 16 * MIB);
	p = mmap(NULL, 16 * MIB, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	p[0] = 1;
	before = reserved();
	fflush(stdout);
	c = fork();
	if (c == 0) {
		CHECK(reserved() - before >= 16 * MIB, "child's copy: %ld", reserved() - before);
		fflush(stdout);
		_exit(failed);
	}
	CHECK(waitpid(c, &status, 0) == c && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	    "child: %#x", status);
	munmap(p, 16 * MIB);
	old = overcommit(2);
	fflush(stdout);
	c = fork();
	if (c == 0)
		as_a_user();
	CHECK(waitpid(c, &status, 0) == c && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	    "limited user: %#x", status);
	overcommit(old);
	if (failed)
		return (1);
	printf("overcommit: ok\n");
	return (0);
}
