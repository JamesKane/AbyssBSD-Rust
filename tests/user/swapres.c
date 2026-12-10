/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * swapres: what vm.swap_reserved counts. Anonymous memory by its maximum rights; a private file
 * mapping only once it is writable (at mmap or mprotect); a shared file mapping never; a POSIX
 * shared memory object by its size (ftruncate), until it is shrunk or closed; a System V
 * segment by its size, until it is removed. Exits 0 when every figure is the one FreeBSD 15.1 gives.
 */

#include <sys/param.h>
#include <sys/ipc.h>
#include <sys/mman.h>
#include <sys/shm.h>
#include <sys/stat.h>
#include <sys/sysctl.h>

#include <err.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define	MIB	(1024L * 1024)

static long
reserved(void)
{
	uint64_t v = 0;
	size_t len = sizeof(v);

	sysctlbyname("vm.swap_reserved", &v, &len, NULL, 0);
	return ((long)v);
}

static int failed;

static void
expect(const char *what, long base, long kib)
{
	long got = (reserved() - base) / 1024;

	if (got != kib) {
		printf("swapres: %s: %ld KiB, expected %ld\n", what, got, kib);
		failed = 1;
	}
}

#define	SHOW(what, kib) expect(what, base, kib)

int
main(void)
{
	long base = reserved();
	char path[] = "/tmp/swapres.XXXXXX";
	int fd, sfd, id;
	void *p;
	char *q;

	fd = mkstemp(path);
	ftruncate(fd, 8 * MIB);
	close(fd);
	base = reserved();
	fd = open(path, O_RDONLY);
	p = mmap(NULL, 8 * MIB, PROT_READ, MAP_PRIVATE, fd, 0);
	SHOW("O_RDONLY private PROT_READ", 0);
	munmap(p, 8 * MIB);
	SHOW("  unmapped", 0);
	p = mmap(NULL, 8 * MIB, PROT_READ | PROT_EXEC, MAP_PRIVATE, fd, 0);
	SHOW("O_RDONLY private R|X", 0);
	munmap(p, 8 * MIB);
	close(fd);
	fd = open(path, O_RDWR);
	p = mmap(NULL, 8 * MIB, PROT_READ, MAP_PRIVATE, fd, 0);
	SHOW("O_RDWR private PROT_READ", 0);
	mprotect(p, 8 * MIB, PROT_READ | PROT_WRITE);
	SHOW("  mprotect rw", 8192);
	*(char *)p = 1;
	SHOW("  touched", 8192);
	munmap(p, 8 * MIB);
	SHOW("  unmapped", 0);
	p = mmap(NULL, 8 * MIB, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	SHOW("O_RDWR private RW", 8192);
	munmap(p, 8 * MIB);
	SHOW("  unmapped", 0);
	p = mmap(NULL, 8 * MIB, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	SHOW("O_RDWR shared RW", 0);
	munmap(p, 8 * MIB);
	close(fd);
	unlink(path);
	p = mmap(NULL, 8 * MIB, PROT_NONE, MAP_ANON | MAP_PRIVATE, -1, 0);
	SHOW("anon PROT_NONE", 0);
	mprotect(p, 8 * MIB, PROT_READ | PROT_WRITE);
	SHOW("  mprotect rw", 8192);
	munmap(p, 8 * MIB);
	sfd = shm_open(SHM_ANON, O_RDWR, 0600);
	SHOW("shm_open", 0);
	ftruncate(sfd, 8 * MIB);
	SHOW("  ftruncate 8M", 8192);
	p = mmap(NULL, 8 * MIB, PROT_READ | PROT_WRITE, MAP_SHARED, sfd, 0);
	SHOW("  mapped shared", 8192);
	munmap(p, 8 * MIB);
	SHOW("  unmapped", 8192);
	ftruncate(sfd, 4 * MIB);
	SHOW("  ftruncate 4M", 4096);
	close(sfd);
	SHOW("  closed", 0);
	id = shmget(IPC_PRIVATE, 8 * MIB, IPC_CREAT | 0600);
	SHOW("shmget 8M", 8192);
	q = shmat(id, NULL, 0);
	SHOW("  shmat", 8192);
	shmdt(q);
	shmctl(id, IPC_RMID, NULL);
	SHOW("  removed", 0);
	(void)q;
	if (!failed)
		printf("swapres: ok\n");
	return (failed);
}
