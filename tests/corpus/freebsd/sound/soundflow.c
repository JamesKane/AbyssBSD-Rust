/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * soundflow [unplug]: what soundreq.c leaves out because it needs data moving or other
 * processes: the `/dev/sndstat` nvlist requests, synchronization groups, triggers and
 * `mmap` of a channel buffer with the channel running, readiness while it drains, capture,
 * and (`unplug`) a device unloaded under an open channel. It plays only silence. Anything that
 * depends on time prints a yes or no, never the number. Run on FreeBSD 15.1 by
 * `cargo xtask --remote freebsd-record --sound`; docs/AUDIO.md section 5.2 keeps its output
 * as the reference for the sound face.
 */

#include <sys/types.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/nv.h>
#include <sys/soundcard.h>
#include <sys/sndstat.h>
#include <sys/wait.h>

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define	ERR(rc)	(rc) < 0 ? errno : 0, (rc) < 0 ? strerror(errno) : ""

static void
ms(int n)
{
	usleep(n * 1000);
}

static int
opendsp(int flags)
{
	int fd = open("/dev/dsp", flags), v;

	if (fd < 0) {
		printf("open /dev/dsp failed errno=%d (%s)\n", errno, strerror(errno));
		return (-1);
	}
	v = AFMT_S16_LE;
	ioctl(fd, SNDCTL_DSP_SETFMT, &v);
	v = 2;
	ioctl(fd, SNDCTL_DSP_CHANNELS, &v);
	v = 48000;
	ioctl(fd, SNDCTL_DSP_SPEED, &v);
	return (fd);
}

static void
nvlist_requests(void)
{
	struct sndstioc_nv_arg arg;
	nvlist_t *nvl;
	int fd, rc;

	printf("\n## sndstat nvlist requests\n");
	fd = open("/dev/sndstat", O_RDONLY);
	rc = ioctl(fd, SNDSTIOC_REFRESH_DEVS, NULL);
	printf("SNDSTIOC_REFRESH_DEVS rc=%d errno=%d (%s)\n", rc, ERR(rc));
	memset(&arg, 0, sizeof(arg));
	rc = ioctl(fd, SNDSTIOC_GET_DEVS, &arg);
	printf("SNDSTIOC_GET_DEVS size query: rc=%d errno=%d (%s) nbytes>0=%d\n", rc, ERR(rc),
	    arg.nbytes > 0);
	arg.buf = malloc(arg.nbytes);
	rc = ioctl(fd, SNDSTIOC_GET_DEVS, &arg);
	printf("SNDSTIOC_GET_DEVS fetch: rc=%d errno=%d (%s)\n", rc, ERR(rc));
	nvl = nvlist_unpack(arg.buf, arg.nbytes, 0);
	printf("unpacked=%d\n", nvl != NULL);
	if (nvl != NULL) {
		printf("--- nvlist\n");
		fflush(stdout);
		nvlist_fdump(nvl, stdout);
		fflush(stdout);
		printf("--- end\n");
	}
	/* A buffer too small. */
	arg.nbytes = 4;
	rc = ioctl(fd, SNDSTIOC_GET_DEVS, &arg);
	printf("SNDSTIOC_GET_DEVS with 4 bytes: rc=%d errno=%d (%s)\n", rc, ERR(rc));
	rc = ioctl(fd, SNDSTIOC_GET_DEVS, NULL);
	printf("SNDSTIOC_GET_DEVS with no argument: rc=%d errno=%d (%s)\n", rc, ERR(rc));
	/*
	 * Devices a program adds belong to the open file, and need it opened for writing: a read-only
	 * descriptor gets EPERM. A device needs a node, a description, both channel counts, and rates
	 * and formats for each direction it has.
	 */
	{
		nvlist_t *list = nvlist_create(0), *dev = nvlist_create(0);
		size_t sz;
		void *p;
		int wfd;

		nvlist_add_string(dev, SNDST_DSPS_NAMEUNIT, "user0");
		nvlist_add_string(dev, SNDST_DSPS_DEVNODE, "dsp99");
		nvlist_add_string(dev, SNDST_DSPS_DESC, "A device a program added");
		nvlist_add_number(dev, SNDST_DSPS_PCHAN, 1);
		nvlist_add_number(dev, SNDST_DSPS_RCHAN, 0);
		nvlist_add_number(dev, "pminrate", 8000);
		nvlist_add_number(dev, "pmaxrate", 48000);
		nvlist_add_number(dev, "pfmts", AFMT_S16_LE);
		nvlist_add_nvlist_array(list, SNDST_DSPS, (const nvlist_t *const *)&dev, 1);
		p = nvlist_pack(list, &sz);
		arg.buf = p;
		arg.nbytes = sz;
		rc = ioctl(fd, SNDSTIOC_ADD_USER_DEVS, &arg);
		printf("SNDSTIOC_ADD_USER_DEVS on a read-only descriptor: rc=%d errno=%d (%s)\n", rc,
		    ERR(rc));
		rc = ioctl(fd, SNDSTIOC_FLUSH_USER_DEVS, NULL);
		printf("SNDSTIOC_FLUSH_USER_DEVS on a read-only descriptor: rc=%d errno=%d (%s)\n", rc,
		    ERR(rc));
		close(fd);
		wfd = open("/dev/sndstat", O_RDWR);
		printf("open /dev/sndstat O_RDWR: fd>=0:%d\n", wfd >= 0);
		rc = ioctl(wfd, SNDSTIOC_ADD_USER_DEVS, &arg);
		printf("SNDSTIOC_ADD_USER_DEVS (one device): rc=%d errno=%d (%s)\n", rc, ERR(rc));
		{
			char text[4096];
			ssize_t n;

			memset(&arg, 0, sizeof(arg));
			ioctl(wfd, SNDSTIOC_GET_DEVS, &arg);
			arg.buf = malloc(arg.nbytes);
			ioctl(wfd, SNDSTIOC_GET_DEVS, &arg);
			nvl = nvlist_unpack(arg.buf, arg.nbytes, 0);
			printf("--- nvlist with the added device\n");
			fflush(stdout);
			if (nvl != NULL)
				nvlist_fdump(nvl, stdout);
			fflush(stdout);
			printf("--- end\n--- text from the same descriptor\n");
			n = read(wfd, text, sizeof(text) - 1);
			if (n > 0) {
				text[n] = 0;
				fputs(text, stdout);
			}
			printf("--- end\n--- text after SNDSTIOC_REFRESH_DEVS\n");
			ioctl(wfd, SNDSTIOC_REFRESH_DEVS, NULL);
			lseek(wfd, 0, SEEK_SET);
			n = read(wfd, text, sizeof(text) - 1);
			if (n > 0) {
				text[n] = 0;
				fputs(text, stdout);
			}
			printf("--- end\n");
		}
		/* Another descriptor does not see it. */
		fflush(stdout);
		system("echo '--- text from another descriptor'; cat /dev/sndstat; echo '--- end'");
		rc = ioctl(wfd, SNDSTIOC_FLUSH_USER_DEVS, NULL);
		printf("SNDSTIOC_FLUSH_USER_DEVS: rc=%d errno=%d (%s)\n", rc, ERR(rc));
		arg.buf = p;
		arg.nbytes = 3;
		rc = ioctl(wfd, SNDSTIOC_ADD_USER_DEVS, &arg);
		printf("SNDSTIOC_ADD_USER_DEVS with a short buffer: rc=%d errno=%d (%s)\n", rc, ERR(rc));
		arg.nbytes = SNDST_UNVLBUF_MAX + 1;
		rc = ioctl(wfd, SNDSTIOC_ADD_USER_DEVS, &arg);
		printf("SNDSTIOC_ADD_USER_DEVS over the size limit: rc=%d errno=%d (%s)\n", rc, ERR(rc));
		close(wfd);
		return;
	}
}

static void
syncgroups(void)
{
	oss_syncgroup sg;
	int a, b, v, rc;

	printf("\n## synchronization groups\n");
	a = opendsp(O_WRONLY);
	b = opendsp(O_WRONLY);
	memset(&sg, 0, sizeof(sg));
	sg.id = 0;
	sg.mode = PCM_ENABLE_OUTPUT;
	rc = ioctl(a, SNDCTL_DSP_SYNCGROUP, &sg);
	printf("SNDCTL_DSP_SYNCGROUP new group: rc=%d errno=%d (%s) id>0=%d\n", rc, ERR(rc),
	    sg.id > 0);
	if (rc == 0) {
		rc = ioctl(b, SNDCTL_DSP_SYNCGROUP, &sg);
		printf("SNDCTL_DSP_SYNCGROUP join: rc=%d errno=%d (%s)\n", rc, ERR(rc));
		v = 0;
		ioctl(a, SNDCTL_DSP_GETTRIGGER, &v);
		printf("trigger before start: %#x\n", v);
		v = sg.id;
		rc = ioctl(a, SNDCTL_DSP_SYNCSTART, &v);
		printf("SNDCTL_DSP_SYNCSTART: rc=%d errno=%d (%s)\n", rc, ERR(rc));
		v = 0;
		ioctl(a, SNDCTL_DSP_GETTRIGGER, &v);
		printf("trigger a after start: %#x\n", v);
		v = 0;
		ioctl(b, SNDCTL_DSP_GETTRIGGER, &v);
		printf("trigger b after start: %#x\n", v);
	}
	sg.id = 9999;
	rc = ioctl(a, SNDCTL_DSP_SYNCGROUP, &sg);
	printf("SNDCTL_DSP_SYNCGROUP join a group that does not exist: rc=%d errno=%d (%s)\n", rc,
	    ERR(rc));
	v = 9999;
	rc = ioctl(a, SNDCTL_DSP_SYNCSTART, &v);
	printf("SNDCTL_DSP_SYNCSTART of a group that does not exist: rc=%d errno=%d (%s)\n", rc,
	    ERR(rc));
	close(a);
	close(b);
}

static void
flowing(void)
{
	static char silence[1 << 16];
	audio_buf_info bi;
	count_info ci;
	struct pollfd pfd;
	int fd, v, rc, before, after;
	ssize_t n;

	printf("\n## triggers and readiness with data flowing\n");
	fd = opendsp(O_RDWR);
	/* Not started until the first write or a trigger: the first write starts it. */
	v = 0;
	ioctl(fd, SNDCTL_DSP_SETTRIGGER, &v);
	v = 0;
	ioctl(fd, SNDCTL_DSP_GETTRIGGER, &v);
	printf("trigger after SETTRIGGER 0: %#x\n", v);
	ioctl(fd, SNDCTL_DSP_GETOSPACE, &bi);
	before = bi.bytes;
	n = write(fd, silence, 8192);
	printf("write 8192 with the trigger off: n=%zd\n", n);
	v = 0;
	ioctl(fd, SNDCTL_DSP_GETTRIGGER, &v);
	printf("trigger after the write: %#x\n", v);
	ioctl(fd, SNDCTL_DSP_GETOSPACE, &bi);
	after = bi.bytes;
	printf("free space fell by the write (%d -> %d): %d\n", before, after, after < before);
	ms(200);
	ioctl(fd, SNDCTL_DSP_GETOSPACE, &bi);
	printf("free space grew while it played: %d\n", bi.bytes > after);
	memset(&ci, 0, sizeof(ci));
	rc = ioctl(fd, SNDCTL_DSP_GETOPTR, &ci);
	printf("GETOPTR rc=%d errno=%d (%s) bytes>0=%d blocks>=0=%d\n", rc, ERR(rc), ci.bytes > 0,
	    ci.blocks >= 0);
	/* Readiness: a full channel blocks, a drained one is writable. */
	fcntl(fd, F_SETFL, O_NONBLOCK);
	pfd.fd = fd;
	pfd.events = POLLOUT;
	rc = poll(&pfd, 1, 0);
	printf("poll POLLOUT, mostly empty: rc=%d writable=%d\n", rc, (pfd.revents & POLLOUT) != 0);
	n = 0;
	for (int i = 0; i < 64; i++) {
		ssize_t w = write(fd, silence, sizeof(silence));

		if (w < 0) {
			printf("nonblocking write filled the channel after >0 bytes=%d: errno=%d (%s)\n",
			    n > 0, errno, strerror(errno));
			break;
		}
		n += w;
	}
	rc = poll(&pfd, 1, 0);
	printf("poll POLLOUT, full: rc=%d writable=%d\n", rc, (pfd.revents & POLLOUT) != 0);
	rc = poll(&pfd, 1, 3000);
	printf("poll POLLOUT, 3 s: rc=%d writable=%d\n", rc, (pfd.revents & POLLOUT) != 0);
	fcntl(fd, F_SETFL, 0);
	rc = ioctl(fd, SNDCTL_DSP_SYNC);
	printf("SNDCTL_DSP_SYNC drains: rc=%d errno=%d (%s)\n", rc, ERR(rc));
	ioctl(fd, SNDCTL_DSP_GETOSPACE, &bi);
	printf("free space after SYNC equals the whole buffer: %d\n", bi.bytes == bi.fragstotal * bi.fragsize);
	/* Stopping: HALT discards what is queued. */
	write(fd, silence, sizeof(silence));
	rc = ioctl(fd, SNDCTL_DSP_HALT);
	printf("SNDCTL_DSP_HALT after a write: rc=%d errno=%d (%s)\n", rc, ERR(rc));
	ioctl(fd, SNDCTL_DSP_GETOSPACE, &bi);
	printf("free space after HALT equals the whole buffer: %d\n", bi.bytes == bi.fragstotal * bi.fragsize);
	v = 0;
	ioctl(fd, SNDCTL_DSP_GETTRIGGER, &v);
	printf("trigger after HALT: %#x\n", v);
	/* Capture: starts on the first read or a trigger, and produces data. */
	v = PCM_ENABLE_INPUT;
	rc = ioctl(fd, SNDCTL_DSP_SETTRIGGER, &v);
	printf("SETTRIGGER input: rc=%d errno=%d (%s)\n", rc, ERR(rc));
	ms(200);
	ioctl(fd, SNDCTL_DSP_GETISPACE, &bi);
	printf("input bytes ready after 200 ms: %d\n", bi.bytes > 0);
	n = read(fd, silence, 4096);
	printf("read 4096 from a running capture: n=%zd\n", n);
	memset(&ci, 0, sizeof(ci));
	rc = ioctl(fd, SNDCTL_DSP_GETIPTR, &ci);
	printf("GETIPTR rc=%d errno=%d (%s) bytes>0=%d\n", rc, ERR(rc), ci.bytes > 0);
	pfd.events = POLLIN;
	rc = poll(&pfd, 1, 1000);
	printf("poll POLLIN: rc=%d readable=%d\n", rc, (pfd.revents & POLLIN) != 0);
	v = 0;
	ioctl(fd, SNDCTL_DSP_SETTRIGGER, &v);
	close(fd);
}

static void
mapped(void)
{
	static const struct { const char *what; int open; int prot; size_t len; off_t off; } c[] = {
		{ "O_WRONLY, PROT_WRITE, 64 KiB", O_WRONLY, PROT_WRITE, 65536, 0 },
		{ "O_WRONLY, PROT_READ, 64 KiB", O_WRONLY, PROT_READ, 65536, 0 },
		{ "O_WRONLY, PROT_READ|PROT_WRITE, 64 KiB", O_WRONLY, PROT_READ | PROT_WRITE, 65536, 0 },
		{ "O_RDWR, PROT_READ|PROT_WRITE, 64 KiB", O_RDWR, PROT_READ | PROT_WRITE, 65536, 0 },
		{ "O_RDONLY, PROT_READ, 64 KiB", O_RDONLY, PROT_READ, 65536, 0 },
		{ "O_WRONLY, PROT_WRITE, 1 byte", O_WRONLY, PROT_WRITE, 1, 0 },
		{ "O_WRONLY, PROT_WRITE, 16 MiB", O_WRONLY, PROT_WRITE, 16 << 20, 0 },
		{ "O_WRONLY, PROT_WRITE, offset 4096", O_WRONLY, PROT_WRITE, 4096, 4096 },
		{ "O_WRONLY, PROT_WRITE, offset -4096", O_WRONLY, PROT_WRITE, 4096, -4096 },
	};
	audio_buf_info bi;
	count_info ci;
	char *p;
	int fd, v, rc;

	printf("\n## mmap of a channel buffer\n");
	for (size_t i = 0; i < sizeof(c) / sizeof(c[0]); i++) {
		fd = opendsp(c[i].open);
		p = mmap(NULL, c[i].len, c[i].prot, MAP_SHARED, fd, c[i].off);
		if (p == MAP_FAILED)
			printf("mmap %-44s failed errno=%d (%s)\n", c[i].what, errno, strerror(errno));
		else {
			printf("mmap %-44s ok\n", c[i].what);
			munmap(p, c[i].len);
		}
		close(fd);
	}
	/* A mapped channel: runs when triggered, and the pointer moves. */
	fd = opendsp(O_WRONLY);
	p = mmap(NULL, 65536, PROT_WRITE, MAP_SHARED, fd, 0);
	if (p != MAP_FAILED) {
		int rc2;

		memset(p, 0, 65536);
		rc = ioctl(fd, SNDCTL_DSP_GETOSPACE, &bi);
		printf("GETOSPACE on a mapped channel: rc=%d errno=%d (%s) fragsize>0=%d\n", rc, ERR(rc),
		    bi.fragsize > 0);
		v = PCM_ENABLE_OUTPUT;
		rc = ioctl(fd, SNDCTL_DSP_SETTRIGGER, &v);
		printf("SETTRIGGER output on a mapped channel: rc=%d errno=%d (%s)\n", rc, ERR(rc));
		ms(200);
		memset(&ci, 0, sizeof(ci));
		rc = ioctl(fd, SNDCTL_DSP_GETOPTR, &ci);
		printf("GETOPTR after 200 ms: rc=%d errno=%d (%s) bytes>0=%d blocks>0=%d ptr<size=%d\n",
		    rc, ERR(rc), ci.bytes > 0, ci.blocks > 0, ci.ptr < 65536);
		rc2 = write(fd, p, 16);
		printf("write on a mapped channel: n=%d errno=%d (%s)\n", rc2, ERR(rc2));
		v = 0;
		ioctl(fd, SNDCTL_DSP_SETTRIGGER, &v);
		rc = ioctl(fd, SNDCTL_DSP_SETFMT, &(int){ AFMT_U8 });
		printf("SETFMT while mapped: rc=%d errno=%d (%s)\n", rc, ERR(rc));
		munmap(p, 65536);
		printf("munmap then close follows\n");
	}
	close(fd);
}

static void
unplug(void)
{
	static char silence[4096];
	struct pollfd pfd;
	pid_t pid;
	int fd, v, rc, st;
	ssize_t n;

	printf("\n## a device unloaded under an open channel\n");
	fd = opendsp(O_RDWR);
	n = write(fd, silence, sizeof(silence));
	printf("write before: n=%zd\n", n);
	fflush(stdout);
	pid = fork();
	if (pid == 0) {
		rc = system("kldunload snd_dummy 2>&1");
		printf("kldunload with the channel open: status=%d\n", WEXITSTATUS(rc));
		fflush(stdout);
		_exit(0);
	}
	waitpid(pid, &st, 0);
	n = write(fd, silence, sizeof(silence));
	printf("write after the unload attempt: n=%zd errno=%d (%s)\n", n, ERR((int)n));
	close(fd);
	fflush(stdout);
	rc = system("kldunload snd_dummy 2>&1; echo \"kldunload with no channel open: status $?\"; "
	    "ls /dev | grep -c '^dsp' ; cat /dev/sndstat");
	fd = open("/dev/dsp", O_RDWR);
	printf("open /dev/dsp after the unload: fd>=0:%d errno=%d (%s)\n", fd >= 0, ERR(fd));
	(void)pfd;
	(void)v;
}

int
main(int argc, char **argv)
{
	setvbuf(stdout, NULL, _IOLBF, 0);
	if (argc > 1 && strcmp(argv[1], "unplug") == 0) {
		unplug();
		printf("\nsoundflow: done\n");
		return (0);
	}
	nvlist_requests();
	syncgroups();
	flowing();
	mapped();
	printf("\nsoundflow: done\n");
	return (0);
}
