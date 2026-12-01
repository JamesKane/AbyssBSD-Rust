/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * mapremount: nothing written to a file is lost by an unmount (as root). On
 * a new UFS on a memory disk it writes a file through shared mappings in
 * the orders in which forgetting that a page is dirty would lose data (part
 * of a mapping unmapped while another writes on, through translations it
 * already has; a child's inherited mapping writing after the parent's is
 * gone; a page mapped writable again after it was clean), with sync(2)
 * going on all the while. Then it unmounts, mounts again, and reads every
 * page back from the disk, which holds md(4) to filling the pages a read
 * was given, too.
 *
 * Exits 0 on success; prints what failed otherwise. Where there is no
 * newfs(8) (the memory disk's root), it says so and exits 0.
 */

#include <sys/mman.h>
#include <sys/wait.h>

#include <err.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define PG 4096
#define PAGES 2048	/* 8 MiB */
static uint64_t
word(size_t page, int round)
{
	return ((uint64_t)page * 1000003u + round);
}

static void
put(char *m, size_t page, int round)
{
	uint64_t *w = (uint64_t *)(void *)(m + page * PG);

	for (size_t i = 0; i < PG / 8; i++)
		w[i] = word(page, round) + i;
}
/* The round whose bytes page `p` must end with. */
static int
last(size_t p)
{
	return (p % 4 == 0 ? 7 : p % 4 == 1 ? 4 : p % 4 == 2 ? 5 : 6);
}
static char *
map(int fd)
{
	char *m = mmap(NULL, (size_t)PAGES * PG, PROT_READ | PROT_WRITE,
	    MAP_SHARED, fd, 0);

	if (m == MAP_FAILED)
		err(1, "mmap");
	return (m);
}
/* Writes round `round` through `m` to every fourth page, from `first`. */
static void
quarter(char *m, size_t first, int round)
{
	for (size_t p = first; p < PAGES; p += 4)
		put(m, p, round);
}

static void
unmap(char *m, size_t pages)
{
	if (munmap(m, pages * PG) != 0)
		err(1, "munmap");
}

/* The writes, in the file `path`. */
static void
write_it(const char *path)
{
	int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
	pid_t syncer, child;
	char *a, *b, *c, byte;
	int go[2], st;

	if (fd < 0 || ftruncate(fd, (off_t)PAGES * PG) != 0)
		err(1, "%s", path);
	syncer = fork();
	if (syncer == 0) {
		for (;;) {
			sync();
			usleep(20000);
		}
	}
	a = map(fd);
	b = map(fd);
	for (size_t p = 0; p < PAGES; p++)
		put(a, p, 1);
	if (msync(a, (size_t)PAGES * PG, MS_SYNC) != 0)
		err(1, "msync");
	for (size_t p = 0; p < PAGES; p++)
		put(a, p, 2);
	/* Part of one mapping goes, then the rest; the other keeps writing. */
	unmap(a, PAGES / 2);
	quarter(b, 0, 3);
	unmap(a + (size_t)PAGES / 2 * PG, PAGES / 2);
	sync();
	sleep(2);
	/*
	 * Again through translations the staying mapping already has: no fault
	 * marks these, so the pages must still be held dirty for it.
	 */
	quarter(b, 0, 7);
	quarter(b, 1, 4);
	/* A child's inherited mapping writes after the parent's goes. */
	if (pipe(go) != 0)
		err(1, "pipe");
	child = fork();
	if (child == 0) {
		(void)close(go[1]);
		(void)read(go[0], &byte, 1);
		quarter(b, 2, 5);
		_exit(0);
	}
	(void)close(go[0]);
	unmap(b, PAGES);
	sync();
	sleep(2);
	(void)close(go[1]);
	if (waitpid(child, &st, 0) != child || st != 0)
		errx(1, "child %#x", st);
	sync();
	sleep(2);
	/* Mapped writable again after it was clean, and written at once. */
	c = map(fd);
	quarter(c, 3, 6);
	unmap(c, PAGES);
	(void)close(fd);
	if (kill(syncer, SIGKILL) != 0 || waitpid(syncer, &st, 0) != syncer)
		err(1, "syncer");
}

/* How many pages of `path` do not hold their last write. */
static size_t
wrong(const char *path)
{
	uint64_t w[PG / 8];
	size_t bad = 0;
	int fd = open(path, O_RDONLY);

	if (fd < 0)
		err(1, "%s", path);
	for (size_t p = 0; p < PAGES; p++) {
		if (pread(fd, w, PG, (off_t)p * PG) != PG)
			err(1, "pread %zu", p);
		for (size_t i = 0; i < PG / 8; i++) {
			if (w[i] == word(p, last(p)) + i)
				continue;
			if (bad++ < 5)
				printf("mapremount: page %zu: want round %d, "
				    "got %#jx\n", p, last(p), (uintmax_t)w[i]);
			break;
		}
	}
	(void)close(fd);
	return (bad);
}

/* Runs `cmd` with sh(1); exits if it fails. */
static void
sh(const char *fmt, const char *a, const char *b)
{
	char cmd[256];

	snprintf(cmd, sizeof(cmd), fmt, a, b);
	if (system(cmd) != 0)
		errx(1, "failed: %s", cmd);
}

int
main(void)
{
	char dir[] = "/tmp/mapremount.XXXXXX", path[64], md[32] = "";
	size_t bad;
	FILE *p;

	if (access("/sbin/newfs", X_OK) != 0 ||
	    access("/sbin/mdconfig", X_OK) != 0) {
		printf("mapremount: ok (not run: no newfs here)\n");
		return (0);
	}
	if (mkdtemp(dir) == NULL)
		err(1, "mkdtemp");
	p = popen("mdconfig -a -t swap -s 64m", "r");
	if (p == NULL || fgets(md, sizeof(md), p) == NULL || pclose(p) != 0)
		errx(1, "mdconfig");
	md[strcspn(md, "\n")] = '\0';
	sh("newfs -U /dev/%s > /dev/null%s", md, "");
	sh("mount /dev/%s %s", md, dir);
	snprintf(path, sizeof(path), "%s/file", dir);
	write_it(path);
	sh("umount %s%s", dir, "");
	sh("mount /dev/%s %s", md, dir);
	bad = wrong(path);
	sh("umount %s%s", dir, "");
	sh("mdconfig -d -u %s%s", md, "");
	(void)rmdir(dir);
	if (bad != 0) {
		printf("mapremount: %zu of %d pages wrong\n", bad, PAGES);
		return (1);
	}
	printf("mapremount: ok\n");
	return (0);
}
