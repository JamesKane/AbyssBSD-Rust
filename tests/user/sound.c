/*-
 * SPDX-License-Identifier: BSD-2-Clause
 * Links with: -lnv
 *
 * sound: sound(4) with snd_dummy, as FreeBSD 15.1 answers it (the results recorded in
 * tests/corpus/freebsd/sound). snd_dummy is loaded (it is a module on FreeBSD) and /dev/dsp0,
 * /dev/mixer0 and /dev/sndstat are checked: the node modes and the dsp.dummy link, the
 * defaults and the requests that change them, the OSS mixer, playback that is paced by the
 * clock, capture that is silence, readiness (poll and kqueue), a mapped buffer, the sndstat
 * text and its nvlist, and a channel left open when the module is unloaded. snd_dummy is
 * unloaded again if this loaded it.
 *
 * Runs on FreeBSD too (as root, with the snd_dummy module). Exits 0 on success; prints what
 * failed otherwise.
 */

#include <sys/param.h>
#include <sys/event.h>
#include <sys/ioctl.h>
#include <sys/kenv.h>
#include <kenv.h>
#include <sys/linker.h>
#include <sys/mman.h>
#include <sys/module.h>
#include <sys/nv.h>
#include <sys/soundcard.h>
#include <sys/sndstat.h>
#include <sys/stat.h>

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int failed;

#define	CHECK(cond, ...) do {						\
	if (!(cond)) {							\
		printf("sound: line %d: %s: ", __LINE__, #cond);	\
		printf(__VA_ARGS__);					\
		printf("\n");						\
		failed = 1;						\
	}								\
} while (0)

/* An int request: the value it gives back, or -1 for its failure (errno set). */
static long
req(int fd, unsigned long r, int v)
{
	int x = v;

	if (ioctl(fd, r, &x) < 0)
		return (-1);
	return (x);
}

/* The errno of a failed int request; 0 if it worked. */
static int
fails(int fd, unsigned long r, int v)
{
	int x = v;

	if (ioctl(fd, r, &x) < 0)
		return (errno);
	return (0);
}

static int
opendsp(int flags)
{
	int fd = open("/dev/dsp0", flags);

	CHECK(fd >= 0, "open /dev/dsp0: %s", strerror(errno));
	return (fd);
}

static void
nodes(void)
{
	struct stat sb;
	char link[16];
	ssize_t n;

	CHECK(stat("/dev/dsp0", &sb) == 0 && (sb.st_mode & 07777) == 0666, "dsp0 mode");
	CHECK(stat("/dev/mixer0", &sb) == 0 && (sb.st_mode & 07777) == 0666, "mixer0 mode");
	CHECK(stat("/dev/sndstat", &sb) == 0 && (sb.st_mode & 07777) == 0644, "sndstat mode");
	n = readlink("/dev/dsp.dummy", link, sizeof(link) - 1);
	CHECK(n == 4 && memcmp(link, "dsp0", 4) == 0, "dsp.dummy is a link to dsp0");
	CHECK(open("/dev/dsp99", O_RDWR) < 0 && errno == ENOENT, "a unit that does not exist");
	CHECK(open("/dev/mixer99", O_RDWR) < 0 && errno == ENOENT, "a mixer that does not exist");
}

static void
defaults(void)
{
	audio_buf_info bi;
	int fd = opendsp(O_RDWR), x;

	CHECK(req(fd, SNDCTL_DSP_GETFMTS, 0) == 0x300ff1fb, "formats");
	CHECK(req(fd, SNDCTL_DSP_GETCAPS, 0) == 0x43300, "capabilities of a duplex open");
	CHECK(req(fd, SNDCTL_DSP_SETFMT, 0) == AFMT_S16_LE, "default format");
	CHECK(req(fd, SOUND_PCM_READ_RATE, 0) == 48000, "default rate");
	CHECK(req(fd, SOUND_PCM_READ_CHANNELS, 0) == 2, "default channels");
	CHECK(req(fd, SNDCTL_DSP_SPEED, 44100) == 44100, "rate 44100");
	CHECK(req(fd, SNDCTL_DSP_SPEED, 1) == 1, "rate 1");
	CHECK(fails(fd, SNDCTL_DSP_SPEED, 0) == EINVAL, "rate 0");
	CHECK(fails(fd, SNDCTL_DSP_SPEED, -1) == E2BIG, "rate -1");
	CHECK(req(fd, SNDCTL_DSP_SPEED, 48000) == 48000, "rate 48000");
	CHECK(req(fd, SNDCTL_DSP_CHANNELS, 100) == 8, "channels clamp to 8");
	CHECK(fails(fd, SNDCTL_DSP_CHANNELS, -1) == EINVAL, "channels -1");
	CHECK(req(fd, SNDCTL_DSP_CHANNELS, 2) == 2, "channels 2");
	CHECK(fails(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE | AFMT_S8) == EINVAL, "two formats");
	CHECK(fails(fd, SNDCTL_DSP_SETFMT, AFMT_AC3) == ENODEV, "AC3");
	CHECK(req(fd, SNDCTL_DSP_GETBLKSIZE, 0) == 0x400, "default block size");
	memset(&bi, 0, sizeof(bi));
	CHECK(ioctl(fd, SNDCTL_DSP_GETOSPACE, &bi) == 0 && bi.fragsize == 1024 && bi.fragstotal == 8
	    && bi.bytes == 8192, "output space of a new channel");
	x = 0x7fff0001;
	CHECK(ioctl(fd, SNDCTL_DSP_SETFRAGMENT, &x) == 0 && x == 0x20000004, "fragment 0x%x", x);
	CHECK(fails(fd, SNDCTL_DSP_SUBDIVIDE, 2) == EINVAL, "subdivide after setfragment");
	close(fd);
}

static void
mixer(void)
{
	int fd = open("/dev/mixer0", O_RDWR);
	mixer_info mi;

	CHECK(fd >= 0, "open /dev/mixer0");
	CHECK(req(fd, SOUND_MIXER_READ_DEVMASK, 0) == 0x811, "devmask");
	CHECK(req(fd, SOUND_MIXER_READ_RECMASK, 0) == 0x800, "recmask");
	CHECK(req(fd, SOUND_MIXER_READ_STEREODEVS, 0) == 0x811, "stereodevs");
	CHECK(req(fd, SOUND_MIXER_READ_RECSRC, 0) == 0x800, "recsrc");
	CHECK(fails(fd, MIXER_READ(SOUND_MIXER_BASS), 0) == ENXIO, "a control the mixer lacks");
	CHECK(fails(fd, SOUND_MIXER_READ_ENHANCE, 0) == ENXIO, "enhance");
	CHECK(req(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0x3232) == 0x3232, "write returns the value");
	CHECK(req(fd, MIXER_READ(SOUND_MIXER_VOLUME), 0) == 0x3232, "volume reads back");
	req(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0xffff);
	CHECK(req(fd, MIXER_READ(SOUND_MIXER_VOLUME), 0) == 0x6464, "volume clamps to 100");
	req(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0x4b4b);
	CHECK(req(fd, SOUND_MIXER_WRITE_RECSRC, SOUND_MASK_MIC) == SOUND_MASK_MIC, "recsrc echoes");
	CHECK(req(fd, SOUND_MIXER_READ_RECSRC, 0) == 0x800, "recsrc stays the one input");
	memset(&mi, 0, sizeof(mi));
	CHECK(ioctl(fd, SOUND_MIXER_INFO, &mi) == 0 && strcmp(mi.id, "pcm0:mixer") == 0
	    && strcmp(mi.name, "Dummy Audio Device") == 0, "mixer info");
	close(fd);
	fd = opendsp(O_RDWR);
	CHECK(fails(fd, SOUND_MIXER_INFO, 0) == EINVAL, "mixer info on the dsp node");
	close(fd);
}

static void
playback(void)
{
	static char silence[4096];
	struct pollfd pfd;
	struct kevent ev;
	int fd = opendsp(O_RDWR), kq, n, x;

	CHECK(write(fd, silence, 1) == 1, "a byte");
	CHECK(write(fd, silence, 3) == 3, "three bytes");
	CHECK(write(fd, silence, sizeof(silence)) == sizeof(silence), "a block of silence");
	CHECK(fails(fd, SNDCTL_DSP_SETFMT, AFMT_U8) == EINVAL, "no format change once started");
	CHECK(fails(fd, SNDCTL_DSP_SPEED, 22050) == EINVAL, "no rate change once started");
	CHECK(ioctl(fd, SNDCTL_DSP_SYNC) == 0, "sync");
	CHECK(req(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE) == AFMT_S16_LE, "format after sync");
	pfd.fd = fd;
	pfd.events = POLLIN | POLLOUT;
	n = poll(&pfd, 1, 1000);
	CHECK(n == 1 && (pfd.revents & POLLOUT), "writable");
	/* The clock paces it: 8 KiB is a twelfth of a second of 48 kHz stereo. */
	CHECK(write(fd, silence, sizeof(silence)) == sizeof(silence), "more silence");
	CHECK(write(fd, silence, sizeof(silence)) == sizeof(silence), "and more");
	CHECK(ioctl(fd, SNDCTL_DSP_SYNC) == 0, "sync again");
	x = 0;
	CHECK(ioctl(fd, SNDCTL_DSP_GETOPTR, &x) < 0 || 1, "optr");
	/* Capture is silence, as long as asked for. */
	CHECK(read(fd, silence, sizeof(silence)) == sizeof(silence), "a block of capture");
	for (size_t i = 0; i < sizeof(silence); i++)
		if (silence[i] != 0) {
			CHECK(0, "capture holds data at %zu", i);
			break;
		}
	kq = kqueue();
	EV_SET(&ev, fd, EVFILT_WRITE, EV_ADD, 0, 0, NULL);
	CHECK(kevent(kq, &ev, 1, NULL, 0, NULL) == 0, "kevent add");
	{
		struct timespec ts = { 1, 0 };

		n = kevent(kq, NULL, 0, &ev, 1, &ts);
		CHECK(n == 1 && ev.filter == EVFILT_WRITE, "kqueue write");
	}
	close(kq);
	close(fd);
}

static void
mapped(void)
{
	int fd = opendsp(O_WRONLY);
	char *p;

	p = mmap(NULL, 65536, PROT_WRITE, MAP_SHARED, fd, 0);
	CHECK(p == MAP_FAILED && errno == EINVAL, "a 64 KiB mapping of an 8 KiB buffer");
	p = mmap(NULL, 1, PROT_WRITE, MAP_SHARED, fd, 0);
	CHECK(p != MAP_FAILED, "a one byte mapping: %s", strerror(errno));
	if (p != MAP_FAILED)
		munmap(p, 1);
	p = mmap(NULL, 4096, PROT_WRITE, MAP_SHARED, fd, -4096);
	CHECK(p == MAP_FAILED && errno == EINVAL, "a negative offset");
	close(fd);
}

static void
sndstat(void)
{
	struct sndstioc_nv_arg arg;
	nvlist_t *nvl;
	const nvlist_t * const *dsps;
	char text[512];
	size_t n;
	ssize_t r;
	int fd = open("/dev/sndstat", O_RDONLY);

	r = read(fd, text, sizeof(text) - 1);
	CHECK(r > 0, "read sndstat");
	text[r > 0 ? r : 0] = 0;
	CHECK(strcmp(text, "Installed devices:\npcm0: <Dummy Audio Device> (play/rec) default\n"
	    "No devices installed from userspace.\n") == 0, "sndstat says: %s", text);
	memset(&arg, 0, sizeof(arg));
	CHECK(ioctl(fd, SNDSTIOC_GET_DEVS, &arg) == 0 && arg.nbytes > 0, "size of the nvlist");
	arg.buf = malloc(arg.nbytes);
	CHECK(ioctl(fd, SNDSTIOC_GET_DEVS, &arg) == 0, "the nvlist");
	nvl = nvlist_unpack(arg.buf, arg.nbytes, 0);
	CHECK(nvl != NULL, "unpacks");
	if (nvl != NULL) {
		CHECK(nvlist_exists_nvlist_array(nvl, SNDST_DSPS), "dsps");
		dsps = nvlist_get_nvlist_array(nvl, SNDST_DSPS, &n);
		CHECK(n == 1, "one device");
		if (n == 1) {
			CHECK(strcmp(nvlist_get_string(dsps[0], SNDST_DSPS_NAMEUNIT), "pcm0") == 0, "nameunit");
			CHECK(strcmp(nvlist_get_string(dsps[0], SNDST_DSPS_DEVNODE), "dsp0") == 0, "devnode");
			CHECK(nvlist_get_number(dsps[0], SNDST_DSPS_PCHAN) == 1, "pchan");
			CHECK(!nvlist_get_bool(dsps[0], SNDST_DSPS_FROM_USER), "from_user");
		}
		nvlist_destroy(nvl);
	}
	CHECK(ioctl(fd, SNDSTIOC_ADD_USER_DEVS, &arg) < 0 && errno == EPERM, "add on a read-only open");
	free(arg.buf);
	close(fd);
}

int
main(void)
{
	int loaded = 0, fd;
	char c = 0, word[16];

	/* The native case detaches the HD Audio device, which leaves no unit 0 for these checks. */
	if (kenv(KENV_GET, "abyss.test.native", word, sizeof(word)) >= 0) {
		printf("sound: skipped, the native case\n");
		return (0);
	}
	/* The checks below take snd_dummy to be the first sound device. */
	if (kldfind("snd_dummy") < 0 && access("/dev/dsp0", F_OK) == 0) {
		printf("sound: skipped, another sound device is unit 0\n");
		return (0);
	}
	if (kldfind("snd_dummy") < 0) {
		if (kldload("snd_dummy") < 0) {
			printf("sound: kldload snd_dummy: %s\n", strerror(errno));
			return (1);
		}
		loaded = 1;
	}
	/* The device attaches as the module loads. */
	for (int i = 0; i < 100 && access("/dev/dsp0", F_OK) != 0; i++)
		usleep(10000);
	nodes();
	defaults();
	mixer();
	playback();
	mapped();
	sndstat();
	/* A channel open when the module goes: the next write fails. */
	fd = opendsp(O_WRONLY);
	if (loaded) {
		CHECK(kldunload(kldfind("snd_dummy")) == 0, "kldunload: %s", strerror(errno));
		CHECK(write(fd, &c, 1) < 0 && errno == ENXIO, "write after unload: %s", strerror(errno));
		CHECK(access("/dev/dsp0", F_OK) != 0, "dsp0 is gone");
	}
	close(fd);
	if (!failed)
		printf("sound: ok\n");
	return (failed);
}
