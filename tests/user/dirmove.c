/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * dirmove: soft updates with directories that move (as root). On a new UFS
 * on a memory disk it fills directories whose first fragments are on the
 * disk, so that they grow past what follows them and are moved while new
 * entries, and renames over files, still wait. Then it unmounts, and
 * fsck_ffs(8) must find nothing, nor the kernel have logged soft
 * dependencies it could not finish.
 *
 * Exits 0 on success; prints what failed otherwise. Where there is no
 * newfs(8) (the memory disk's root), it says so and exits 0.
 */

#include <sys/stat.h>

#include <err.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define DIRS	24
#define FIRST	6	/* files made, and written out, before the rest */
#define FILES	60	/* files in each directory in the end */

/*
 * Makes `path` with a fragment of data, which tends to take the room after
 * its directory's fragments.
 */
static void
make(const char *path)
{
	static char data[4096];
	int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0644);

	if (fd < 0)
		err(1, "%s", path);
	if (write(fd, data, sizeof(data)) != (ssize_t)sizeof(data))
		err(1, "write %s", path);
	(void)close(fd);
}

/* The long name of file `i` of directory `d`: two to a directory chunk. */
static void
name(char *out, size_t len, const char *top, int d, int i)
{
	snprintf(out, len, "%s/d%d/%0200d", top, d, i);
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

/* How many lines `cmd` prints that hold `what`, printing the first few. */
static int
lines_with(const char *cmd, const char *what, const char *also)
{
	char line[512];
	int n = 0;
	FILE *p = popen(cmd, "r");

	if (p == NULL)
		err(1, "%s", cmd);
	while (fgets(line, sizeof(line), p) != NULL) {
		if (strstr(line, what) == NULL || strstr(line, also) == NULL)
			continue;
		if (n++ < 8)
			printf("dirmove: %s", line);
	}
	(void)pclose(p);
	return (n);
}

int
main(void)
{
	char top[] = "/tmp/dirmove.XXXXXX", md[32] = "";
	char path[320], to[320], cmd[128];
	int complaints, stuck;
	FILE *p;

	if (access("/sbin/newfs", X_OK) != 0 ||
	    access("/sbin/mdconfig", X_OK) != 0 ||
	    access("/sbin/fsck_ffs", X_OK) != 0) {
		printf("dirmove: ok (not run: no newfs here)\n");
		return (0);
	}
	if (mkdtemp(top) == NULL)
		err(1, "mkdtemp");
	p = popen("mdconfig -a -t swap -s 128m", "r");
	if (p == NULL || fgets(md, sizeof(md), p) == NULL || pclose(p) != 0)
		errx(1, "mdconfig");
	md[strcspn(md, "\n")] = '\0';
	sh("newfs -U /dev/%s > /dev/null%s", md, "");
	sh("mount /dev/%s %s", md, top);
	for (int d = 0; d < DIRS; d++) {
		snprintf(path, sizeof(path), "%s/d%d", top, d);
		if (mkdir(path, 0755) != 0)
			err(1, "mkdir %s", path);
		for (int i = 0; i < FIRST; i++) {
			name(path, sizeof(path), top, d, i);
			make(path);
		}
		/* The directory's block is on the disk from here on. */
		sync();
		(void)sleep(1);
		for (int i = FIRST; i < FILES; i++) {
			name(path, sizeof(path), top, d, i);
			make(path);
			/* Now and then, over a file that is on the disk. */
			if (i % 5 == 0 && i / 5 <= FIRST) {
				name(to, sizeof(to), top, d, i / 5 - 1);
				if (rename(path, to) != 0)
					err(1, "rename %s", path);
			}
		}
	}
	sh("umount %s%s", top, "");
	snprintf(cmd, sizeof(cmd), "fsck_ffs -n /dev/%s 2>&1", md);
	/* Every complaint asks whether to repair it. */
	complaints = lines_with(cmd, "?", "");
	if (complaints != 0)
		(void)lines_with(cmd, "", "");
	snprintf(cmd, sizeof(cmd), "ufs: %s: ", md);
	stuck = lines_with("dmesg", cmd, "soft dependencies left");
	sh("mdconfig -d -u %s%s", md, "");
	(void)rmdir(top);
	if (complaints != 0 || stuck != 0) {
		printf("dirmove: fsck_ffs asked %d times; %d soft dependency "
		    "reports\n", complaints, stuck);
		return (1);
	}
	printf("dirmove: ok\n");
	return (0);
}
