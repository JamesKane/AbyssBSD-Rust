/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * mapflags: the mmap and mprotect behavior rtld relies on, as FreeBSD
 * has it: PROT_MAX on both calls, MAP_FIXED | MAP_EXCL, MAP_ALIGNED and
 * MAP_ALIGNED_SUPER, MAP_32BIT, and rtld's way of loading an object (a PROT_NONE
 * reservation, a file mapped MAP_FIXED into it, a relocated page made
 * read-only for RELRO, and bss mapped anonymous over the rest); and which
 * pages already in core a new mapping gets at once (never any past a
 * shrunk object's end); and where writes after a fork go.
 *
 * Exits 0 on success; prints what failed otherwise.
 */

#include <sys/param.h>
#include <sys/types.h>
#include <sys/ipc.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/resource.h>
#include <sys/shm.h>
#include <sys/wait.h>

#include <errno.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int failed;

static void
fail(const char *what)
{
	printf("mapflags: %s (errno %d)\n", what, errno);
	failed = 1;
}

#define	MB	(1024 * 1024)

static void
prot_max(void)
{
	size_t pg = getpagesize();
	char *p;

	errno = 0;
	if (mmap(NULL, pg, PROT_READ | PROT_WRITE | PROT_MAX(PROT_READ),
	    MAP_ANON | MAP_PRIVATE, -1, 0) != MAP_FAILED || errno != ENOTSUP)
		fail("mmap's PROT_MAX without the rights is not ENOTSUP");
	p = mmap(NULL, 2 * pg, PROT_READ | PROT_MAX(PROT_READ | PROT_WRITE),
	    MAP_ANON | MAP_PRIVATE, -1, 0);
	if (p == MAP_FAILED) {
		fail("mmap with PROT_MAX");
		return;
	}
	if (mprotect(p, pg, PROT_READ | PROT_WRITE) != 0)
		fail("mprotect within PROT_MAX");
	p[0] = 1;
	errno = 0;
	if (mprotect(p, pg, PROT_EXEC) == 0 || errno != EACCES)
		fail("mprotect beyond PROT_MAX is not EACCES");

	/* mprotect's own PROT_MAX lowers the maximum, never raises it. */
	if (mprotect(p, pg, PROT_READ | PROT_MAX(PROT_READ)) != 0)
		fail("mprotect lowering PROT_MAX");
	errno = 0;
	if (mprotect(p, pg, PROT_READ | PROT_WRITE) == 0 || errno != EACCES)
		fail("mprotect past a lowered PROT_MAX is not EACCES");
	errno = 0;
	if (mprotect(p, pg, PROT_READ | PROT_MAX(PROT_READ | PROT_WRITE)) == 0 ||
	    errno != EACCES)
		fail("mprotect raising PROT_MAX is not EACCES");
	errno = 0;
	if (mprotect(p, pg, PROT_READ | PROT_WRITE | PROT_MAX(PROT_READ)) == 0 ||
	    errno != ENOTSUP)
		fail("mprotect's PROT_MAX without the rights is not ENOTSUP");
	/* The second page kept its maximum. */
	if (mprotect(p + pg, pg, PROT_READ | PROT_WRITE) != 0)
		fail("mprotect next to a lowered PROT_MAX");
	if (p[0] != 1)
		fail("the page lost its contents");
	munmap(p, 2 * pg);
}

static void
excl(void)
{
	size_t pg = getpagesize();
	char *p, *q;

	p = mmap(NULL, 4 * pg, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE,
	    -1, 0);
	if (p == MAP_FAILED) {
		fail("mmap");
		return;
	}
	errno = 0;
	if (mmap(p, pg, PROT_READ, MAP_ANON | MAP_PRIVATE | MAP_EXCL, -1, 0) !=
	    MAP_FAILED || errno != EINVAL)
		fail("MAP_EXCL without MAP_FIXED is not EINVAL");
	errno = 0;
	if (mmap(p + pg, pg, PROT_READ, MAP_ANON | MAP_PRIVATE | MAP_FIXED |
	    MAP_EXCL, -1, 0) != MAP_FAILED || errno != ENOMEM)
		fail("MAP_EXCL over a mapping is not ENOMEM");
	munmap(p + 2 * pg, pg);
	q = mmap(p + 2 * pg, pg, PROT_READ, MAP_ANON | MAP_PRIVATE | MAP_FIXED |
	    MAP_EXCL, -1, 0);
	if (q != p + 2 * pg)
		fail("MAP_EXCL into a hole");
	/* Without MAP_EXCL, MAP_FIXED replaces. */
	p[pg] = 1;
	if (mmap(p + pg, pg, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE |
	    MAP_FIXED, -1, 0) != p + pg || p[pg] != 0)
		fail("MAP_FIXED over a mapping");
	munmap(p, 4 * pg);
}

static void
aligned(void)
{
	char *p;

	errno = 0;
	if (mmap(NULL, MB, PROT_READ, MAP_ANON | MAP_PRIVATE | MAP_ALIGNED(11),
	    -1, 0) != MAP_FAILED || errno != EINVAL)
		fail("MAP_ALIGNED below a page is not EINVAL");
	p = mmap(NULL, MB, PROT_READ, MAP_ANON | MAP_PRIVATE | MAP_ALIGNED(20),
	    -1, 0);
	if (p == MAP_FAILED || ((uintptr_t)p & (MB - 1)) != 0)
		fail("MAP_ALIGNED(20)");
	else
		munmap(p, MB);
	/* A superpage on both architectures: 2 MiB. */
	p = mmap(NULL, 8 * MB, PROT_READ, MAP_ANON | MAP_PRIVATE |
	    MAP_ALIGNED_SUPER, -1, 0);
	if (p == MAP_FAILED || ((uintptr_t)p & (2 * MB - 1)) != 0)
		fail("MAP_ALIGNED_SUPER");
	else
		munmap(p, 8 * MB);
	/* A fixed address need only be a page's. */
	p = mmap(NULL, 2 * MB, PROT_NONE, MAP_ANON | MAP_PRIVATE |
	    MAP_ALIGNED(20), -1, 0);
	if (p == MAP_FAILED) {
		fail("a reservation");
		return;
	}
	if (mmap(p + getpagesize(), MB, PROT_READ, MAP_ANON | MAP_PRIVATE |
	    MAP_FIXED | MAP_ALIGNED(20), -1, 0) != p + getpagesize())
		fail("MAP_FIXED off its MAP_ALIGNED");
	munmap(p, 2 * MB);
}

/* MAP_32BIT: in the low 2 GiB; the two reserved flags are ignored. */
static void
low(void)
{
	size_t pg = getpagesize();
	char *p;

	p = mmap(NULL, pg, PROT_READ, MAP_ANON | MAP_PRIVATE | MAP_32BIT, -1, 0);
	if (p == MAP_FAILED || (uintptr_t)p + pg > (1UL << 31))
		fail("MAP_32BIT");
	else
		munmap(p, pg);
	p = mmap((void *)(1UL << 40), pg, PROT_READ, MAP_ANON | MAP_PRIVATE |
	    MAP_32BIT, -1, 0);
	if (p == MAP_FAILED || (uintptr_t)p + pg > (1UL << 31))
		fail("MAP_32BIT with a high hint");
	else
		munmap(p, pg);
	errno = 0;
	if (mmap((void *)((1UL << 31) - pg), 2 * pg, PROT_READ, MAP_ANON |
	    MAP_PRIVATE | MAP_FIXED | MAP_32BIT, -1, 0) != MAP_FAILED ||
	    errno != EINVAL)
		fail("MAP_32BIT | MAP_FIXED past 2 GiB is not EINVAL");
	p = mmap(NULL, pg, PROT_READ, MAP_ANON | MAP_PRIVATE |
	    MAP_RESERVED0020 | MAP_RESERVED0040, -1, 0);
	if (p == MAP_FAILED)
		fail("the reserved flags");
	else
		munmap(p, pg);
}

/* What rtld's map_object and relocation do with an object. */
static void
load_like_rtld(void)
{
	size_t pg = getpagesize();
	char path[] = "/tmp/mapflags.XXXXXX";
	char buf[4096 * 4], *base, *seg;
	int fd;

	fd = mkstemp(path);
	if (fd < 0) {
		fail("mkstemp");
		return;
	}
	unlink(path);
	memset(buf, 'f', sizeof(buf));
	if (pg > sizeof(buf) / 2 || ftruncate(fd, 2 * pg) != 0 ||
	    pwrite(fd, buf, 2 * pg, 0) != (ssize_t)(2 * pg)) {
		fail("the object file");
		close(fd);
		return;
	}
	base = mmap(NULL, 2 * MB, PROT_NONE, MAP_ANON | MAP_PRIVATE |
	    MAP_NOCORE | MAP_ALIGNED_SUPER, -1, 0);
	if (base == MAP_FAILED) {
		fail("the reservation");
		close(fd);
		return;
	}
	/* Text, then data a page further, each from the file. */
	seg = mmap(base, pg, PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_FIXED |
	    MAP_PREFAULT_READ, fd, 0);
	if (seg != base)
		fail("the text segment");
	seg = mmap(base + pg, pg, PROT_READ | PROT_WRITE, MAP_PRIVATE |
	    MAP_FIXED | MAP_PREFAULT_READ, fd, pg);
	if (seg != base + pg)
		fail("the data segment");
	/* bss: anonymous over the next pages. */
	seg = mmap(base + 2 * pg, 3 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE |
	    MAP_ANON | MAP_FIXED, -1, 0);
	if (seg != base + 2 * pg)
		fail("bss");
	if (failed)
		goto out;
	/* Relocate the data page, then make it read-only: RELRO. */
	base[pg] = 'r';
	base[2 * pg] = 'b';
	if (mprotect(base + pg, pg, PROT_READ) != 0)
		fail("mprotect for RELRO");
	if (base[0] != 'f' || base[pg] != 'r' || base[pg + 1] != 'f' ||
	    base[2 * pg] != 'b' || base[3 * pg] != 0)
		fail("the object's contents");
	if (pread(fd, buf, 1, pg) != 1 || buf[0] != 'f')
		fail("a private mapping wrote the file");
	/* The rest of the reservation is still reserved. */
	errno = 0;
	if (mmap(base + 8 * pg, pg, PROT_READ, MAP_ANON | MAP_PRIVATE |
	    MAP_FIXED | MAP_EXCL, -1, 0) != MAP_FAILED || errno != ENOMEM)
		fail("the reservation's tail is not mapped");
out:
	munmap(base, 2 * MB);
	close(fd);
}

#define	PF_PAGES	128	/* more than MAP_PREFAULT_PARTIAL looks at */
#define	PF_PARTIAL	96	/* MAX_INIT_PT */

/*
 * Whether pages [0, n) at p are in core before anything touches them there:
 * 1 each if the page is in [from, to), 0 if not.
 */
static void
in_core(const char *p, size_t n, size_t from, size_t to, const char *what)
{
	char vec[PF_PAGES];
	size_t i;

	if (mincore(p, n * getpagesize(), vec) != 0) {
		fail(what);
		return;
	}
	for (i = 0; i < n; i++)
		if (((vec[i] & MINCORE_INCORE) != 0) != (i >= from && i < to)) {
			printf("mapflags: %s: page %zu is %s\n", what, i,
			    (vec[i] & MINCORE_INCORE) != 0 ? "mapped" :
			    "not mapped");
			failed = 1;
			return;
		}
}

static void
prefault_one(int fd, int flags, size_t to, const char *what)
{
	size_t pg = getpagesize();
	char *p;

	p = mmap(NULL, PF_PAGES * pg, PROT_READ, flags, fd, 0);
	if (p == MAP_FAILED) {
		fail(what);
		return;
	}
	in_core(p, PF_PAGES, 0, to, what);
	/* Mapped read-only: what is there is the object's. */
	if (to > 0 && p[(to - 1) * pg] != 'p')
		fail(what);
	munmap(p, PF_PAGES * pg);
}

/*
 * A new mapping of a file or of shared memory gets the pages already in
 * core: those in its first 96 pages, or with MAP_PREFAULT_READ all of
 * them (vm_mmap_object, vm_map_pmap_enter).
 */
static void
prefault_object(int fd, const char *kind)
{
	size_t pg = getpagesize(), i;
	char *p, name[128];

	if (ftruncate(fd, PF_PAGES * pg) != 0) {
		fail("ftruncate");
		return;
	}
	/* Bring every page in through a mapping, and let it go. */
	p = mmap(NULL, PF_PAGES * pg, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
	    0);
	if (p == MAP_FAILED) {
		fail("mmap to fill");
		return;
	}
	for (i = 0; i < PF_PAGES; i++)
		p[i * pg] = 'p';
	munmap(p, PF_PAGES * pg);

#define	CASE(flags, to, s) do {						\
	snprintf(name, sizeof(name), "%s: %s", kind, s);		\
	prefault_one(fd, flags, to, name);				\
} while (0)
	CASE(MAP_PRIVATE, PF_PARTIAL, "private");
	CASE(MAP_SHARED, PF_PARTIAL, "shared");
	CASE(MAP_PRIVATE | MAP_PREFAULT_READ, PF_PAGES, "MAP_PREFAULT_READ");
#undef CASE

	/* The bound is on the offset into the mapping, not a count. */
	p = mmap(NULL, (PF_PAGES - 16) * pg, PROT_READ, MAP_PRIVATE, fd,
	    16 * pg);
	if (p == MAP_FAILED) {
		fail("mmap at an offset");
		return;
	}
	in_core(p, PF_PAGES - 16, 0, PF_PARTIAL, "at an offset");
	munmap(p, (PF_PAGES - 16) * pg);

	/* Nothing to read or execute, nothing mapped. */
	p = mmap(NULL, PF_PAGES * pg, PROT_NONE, MAP_PRIVATE, fd, 0);
	if (p == MAP_FAILED) {
		fail("mmap of nothing");
		return;
	}
	in_core(p, PF_PAGES, 0, 0, "PROT_NONE");
	munmap(p, PF_PAGES * pg);
}

static void
prefault(void)
{
	char path[] = "/tmp/mapflags.XXXXXX";
	size_t pg = getpagesize(), i;
	char *p;
	int fd, id;

	fd = mkstemp(path);
	if (fd < 0) {
		fail("mkstemp");
		return;
	}
	unlink(path);
	prefault_object(fd, "file");
	close(fd);

	fd = shm_open(SHM_ANON, O_RDWR, 0600);
	if (fd < 0) {
		fail("shm_open");
		return;
	}
	prefault_object(fd, "shm");
	close(fd);

	/* System V shared memory: partial too (shmat). */
	id = shmget(IPC_PRIVATE, PF_PAGES * pg, 0600);
	if (id < 0) {
		fail("shmget");
		return;
	}
	p = shmat(id, NULL, 0);
	if (p == (void *)-1) {
		fail("shmat to fill");
	} else {
		for (i = 0; i < PF_PAGES; i++)
			p[i * pg] = 'p';
		shmdt(p);
		p = shmat(id, NULL, 0);
		if (p == (void *)-1) {
			fail("shmat");
		} else {
			in_core(p, PF_PAGES, 0, PF_PARTIAL, "shmat");
			shmdt(p);
		}
	}
	shmctl(id, IPC_RMID, NULL);
}

#define	FK_PAGES	8

/* Writes after a fork go where each kind of mapping sends them. */
static void
forked_mappings(void)
{
	size_t pg = getpagesize(), len = FK_PAGES * pg;
	char path[] = "/tmp/mapflags.XXXXXX";
	char *priv, *shared, *file, *zero, c;
	int fd, i, status;
	pid_t child;

	fd = mkstemp(path);
	if (fd < 0 || ftruncate(fd, len) != 0) {
		fail("mkstemp");
		return;
	}
	unlink(path);
	priv = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE,
	    -1, 0);
	shared = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_ANON | MAP_SHARED,
	    -1, 0);
	file = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	zero = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE,
	    -1, 0);
	if (priv == MAP_FAILED || shared == MAP_FAILED || file == MAP_FAILED ||
	    zero == MAP_FAILED || minherit(zero, len, INHERIT_ZERO) != 0) {
		fail("mapping before fork");
		return;
	}
	/* Pages 0, 1 and 5 of each; the rest stay untouched. */
	for (i = 0; i < FK_PAGES; i++)
		if (i == 0 || i == 1 || i == 5)
			priv[i * pg] = shared[i * pg] = file[i * pg] =
			    zero[i * pg] = 'a' + i;

	fflush(stdout);
	child = fork();
	if (child == 0) {
		failed = 0;
		if (priv[5 * pg] != 'f' || shared[5 * pg] != 'f' ||
		    file[5 * pg] != 'f' || zero[5 * pg] != 0)
			fail("what the child reads");
		priv[0] = 'P';
		shared[0] = 'S';
		file[0] = 'F';
		priv[pg] = 'P';
		fflush(stdout);
		_exit(failed);
	}
	if (child < 0 || waitpid(child, &status, 0) != child ||
	    !WIFEXITED(status) || WEXITSTATUS(status) != 0)
		fail("the forked child");
	if (priv[0] != 'a' || priv[pg] != 'b')
		fail("a child's private write reached its parent");
	if (shared[0] != 'S' || file[0] != 'F')
		fail("a child's shared write did not reach its parent");
	if (msync(file, len, MS_SYNC) != 0 || pread(fd, &c, 1, 0) != 1 ||
	    c != 'F')
		fail("a child's write did not reach the file");
	/* And the parent writes again after the child. */
	priv[0] = 'q';
	file[0] = 'g';
	if (priv[0] != 'q' || pread(fd, &c, 1, 0) != 1 || c != 'g')
		fail("the parent's writes after the child");
	close(fd);
	munmap(priv, len);
	munmap(shared, len);
	munmap(file, len);
	munmap(zero, len);
}

/* The signal a child gets reading or writing *p; 0 if the access works. */
static int
child_access(char *p, int write)
{
	struct rlimit none = { 0, 0 };
	volatile char *v = p;
	int status;
	pid_t child;

	fflush(stdout);
	child = fork();
	if (child == 0) {
		(void)setrlimit(RLIMIT_CORE, &none);
		if (write)
			*v = 'w';
		else
			(void)*v;
		_exit(0);
	}
	if (child < 0 || waitpid(child, &status, 0) != child)
		return (-1);
	return (WIFSIGNALED(status) ? WTERMSIG(status) : 0);
}

static void
expect_access(char *p, int write, int want, const char *what)
{
	int got = child_access(p, write);

	if (got != want) {
		printf("mapflags: %s: signal %d, not %d\n", what, got, want);
		failed = 1;
	}
}

/*
 * A shared memory object cut short while mapped: no mapping made ahead of
 * a fault, whether by fork, mmap or the pages beside a fault, reaches
 * what was cut off.
 */
static void
shrunk_object(void)
{
	size_t pg = getpagesize();
	char *old, *p, vec[2];
	int fd;

	fd = shm_open(SHM_ANON, O_RDWR, 0600);
	if (fd < 0 || ftruncate(fd, 2 * pg) != 0) {
		fail("shm_open");
		return;
	}
	old = mmap(NULL, 2 * pg, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (old == MAP_FAILED) {
		fail("mmap");
		return;
	}
	old[0] = '1';
	old[pg] = '2';
	if (ftruncate(fd, pg) != 0) {
		fail("ftruncate to shrink");
		return;
	}
	expect_access(old + pg, 0, SIGBUS, "past the end, after fork");

	p = mmap(NULL, 2 * pg, PROT_READ, MAP_SHARED | MAP_PREFAULT_READ, fd,
	    0);
	if (p == MAP_FAILED || mincore(p, 2 * pg, vec) != 0) {
		fail("mmap past the end");
		return;
	}
	if ((vec[1] & MINCORE_INCORE) != 0)
		fail("past the end is mapped ahead by mmap");
	expect_access(p + pg, 0, SIGBUS, "past the end, after mmap");
	munmap(p, 2 * pg);

	/* PROT_NONE maps nothing ahead: the fault on page 0 comes first. */
	p = mmap(NULL, 2 * pg, PROT_NONE, MAP_SHARED, fd, 0);
	if (p == MAP_FAILED || mprotect(p, 2 * pg, PROT_READ) != 0 ||
	    p[0] != '1') {
		fail("mmap to fault");
		return;
	}
	expect_access(p + pg, 0, SIGBUS, "past the end, beside a fault");
	munmap(p, 2 * pg);

	/* A private mapping: a read finds the end; a write gets its copy. */
	p = mmap(NULL, 2 * pg, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	if (p == MAP_FAILED) {
		fail("private mmap past the end");
		return;
	}
	expect_access(p + pg, 0, SIGBUS, "past the end, private read");
	expect_access(p + pg, 1, 0, "past the end, private write");
	munmap(p, 2 * pg);
	munmap(old, 2 * pg);
	close(fd);
}

static sigjmp_buf fault_jump;

static void
fault_caught(int sig)
{
	siglongjmp(fault_jump, sig);
}

/* This process's own read of *p: the byte, or minus the signal it gets. */
static int
own_read(const char *p)
{
	struct sigaction sa, old_bus, old_segv;
	int got;

	memset(&sa, 0, sizeof(sa));
	sa.sa_handler = fault_caught;
	sigaction(SIGBUS, &sa, &old_bus);
	sigaction(SIGSEGV, &sa, &old_segv);
	got = sigsetjmp(fault_jump, 1);
	if (got == 0)
		got = *(const volatile char *)p;
	else
		got = -got;
	sigaction(SIGBUS, &old_bus, NULL);
	sigaction(SIGSEGV, &old_segv, NULL);
	return (got);
}

static void
expect_read(const char *p, int want, const char *kind, const char *what)
{
	int got = own_read(p);

	if (got != want) {
		printf("mapflags: %s, %s: read %d, not %d\n", kind, what, got,
		    want);
		failed = 1;
	}
}

/*
 * Mappings made before an object is cut short lose the pages past its new
 * end (vm_object_page_remove); a private copy already taken stays.  Past
 * the end through a private copy's shadow, a file on a disk still ends
 * (its pager says so) and shared memory reads as zeros: shadowed is which.
 */
static void
shrunk_under_mappings(int fd, const char *kind, int shadowed)
{
	size_t pg = getpagesize(), len = 3 * pg;
	char *shared, *seen, *wrote0, *wrote1;

	if (ftruncate(fd, len) != 0) {
		fail("ftruncate");
		return;
	}
	shared = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	seen = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	wrote0 = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	wrote1 = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	if (shared == MAP_FAILED || seen == MAP_FAILED ||
	    wrote0 == MAP_FAILED || wrote1 == MAP_FAILED) {
		fail("mmap");
		return;
	}
	shared[0] = '0';
	shared[pg] = '1';
	shared[2 * pg] = '2';
	if (seen[pg] != '1')
		fail("a private mapping's read");
	wrote0[0] = 'w';	/* it has a copy of its own, of page 0 */
	wrote1[pg] = 'x';	/* and this one, of page 1 */
	if (ftruncate(fd, pg) != 0) {
		fail("ftruncate to shrink");
		return;
	}
	expect_read(shared + pg, -SIGBUS, kind, "shared, written before");
	expect_read(shared + 2 * pg, -SIGBUS, kind, "shared, further on");
	expect_read(shared, '0', kind, "shared, before the end");
	expect_read(seen + pg, -SIGBUS, kind, "private, read before");
	expect_read(wrote0, 'w', kind, "private, own copy before the end");
	expect_read(wrote0 + pg, shadowed, kind,
	    "private with a copy, past the end");
	expect_read(wrote1 + pg, 'x', kind, "private, own copy past the end");
	/* Grown again, what was cut off reads as zeros everywhere. */
	if (ftruncate(fd, len) != 0) {
		fail("ftruncate to grow");
		return;
	}
	expect_read(shared + 2 * pg, 0, kind, "shared, grown again");
	expect_read(seen + pg, 0, kind, "private, grown again");
	shared[2 * pg] = 'n';
	expect_read(seen + 2 * pg, 'n', kind, "private sees a new write");
	munmap(shared, len);
	munmap(seen, len);
	munmap(wrote0, len);
	munmap(wrote1, len);
}

static void
shrunk_mappings(void)
{
	char path[1024];
	const char *dir = getenv("MAPFLAGS_DIR");
	struct statfs fs;
	int fd;

	fd = shm_open(SHM_ANON, O_RDWR, 0600);
	if (fd < 0) {
		fail("shm_open");
		return;
	}
	shrunk_under_mappings(fd, "shm", 0);
	close(fd);
	snprintf(path, sizeof(path), "%s/mapflags.XXXXXX",
	    dir != NULL ? dir : "/tmp");
	fd = mkstemp(path);
	if (fd < 0 || fstatfs(fd, &fs) != 0) {
		fail("mkstemp");
		return;
	}
	unlink(path);
	/* tmpfs keeps a file in swap-backed memory, and ends as it does. */
	shrunk_under_mappings(fd, "file",
	    strcmp(fs.f_fstypename, "tmpfs") == 0 ? 0 : -SIGBUS);
	close(fd);
	/* And past the end of a file that was never longer. */
	snprintf(path, sizeof(path), "%s/mapflags.XXXXXX",
	    dir != NULL ? dir : "/tmp");
	fd = mkstemp(path);
	if (fd < 0 || write(fd, "s", 1) != 1) {
		fail("a short file");
		return;
	}
	unlink(path);
	{
		size_t pg = getpagesize();
		char *p = mmap(NULL, 2 * pg, PROT_READ, MAP_SHARED, fd, 0);

		if (p == MAP_FAILED) {
			fail("mmap past a short file's end");
			return;
		}
		expect_read(p, 's', "file", "a short file's byte");
		expect_read(p + pg, -SIGBUS, "file", "past a short file's end");
		munmap(p, 2 * pg);
	}
	close(fd);
}

int
main(void)
{
	prot_max();
	excl();
	aligned();
	low();
	load_like_rtld();
	prefault();
	forked_mappings();
	shrunk_object();
	shrunk_mappings();
	if (failed)
		return (1);
	printf("mapflags: ok\n");
	return (0);
}
