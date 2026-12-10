/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * soundreq [dsp [mixer]]: records what FreeBSD's sound(4) answers to the OSS requests and the
 * file operations on a device node: the return value, errno, and the value the request gave
 * back. It plays nothing audible (silence is written to the device). Anything that depends on
 * time or on the process (positions, delays, pids, commands) prints only its status. Run on
 * FreeBSD 15.1 by `cargo xtask --remote freebsd-record --sound`, whose output docs/AUDIO.md
 * section 5.2 keeps as the reference the AbyssBSD sound face is compared with.
 */

#include <sys/types.h>
#include <sys/ioctl.h>
#include <sys/soundcard.h>
#include <sys/stat.h>

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static const char *dsp_path = "/dev/dsp";
static const char *mixer_path = "/dev/mixer";

#define	STATUS(rc)	printf(" rc=%d errno=%d (%s)\n", (rc), (rc) < 0 ? errno : 0, \
			    (rc) < 0 ? strerror(errno) : "")

/* An int request: prints the value sent and the value that came back. */
#define	INT(fd, req, v) do {							\
	int x_ = (v);								\
	int rc_ = ioctl((fd), (req), &x_);					\
	printf("%-28s in=%#x out=%#x", #req, (unsigned)(v), (unsigned)x_);	\
	STATUS(rc_);								\
} while (0)

/* An int request whose value is a position or a time: only its status. */
#define	INTQ(fd, req, v) do {							\
	int x_ = (v);								\
	int rc_ = ioctl((fd), (req), &x_);					\
	printf("%-28s (value not recorded)", #req);				\
	STATUS(rc_);								\
} while (0)

#define	NOARG(fd, req) do {							\
	int rc_ = ioctl((fd), (req));						\
	printf("%-28s", #req);							\
	STATUS(rc_);								\
} while (0)

static int
opened(const char *path, int flags, const char *what)
{
	int fd = open(path, flags);

	printf("open %-12s %-22s fd>=0:%d", path, what, fd >= 0);
	if (fd < 0)
		printf(" errno=%d (%s)", errno, strerror(errno));
	printf("\n");
	return (fd);
}

static void
section(const char *s)
{
	printf("\n## %s\n", s);
}

static void
space(int fd, unsigned long req, const char *name)
{
	audio_buf_info bi;
	int rc;

	memset(&bi, 0xaa, sizeof(bi));
	rc = ioctl(fd, req, &bi);
	printf("%-28s fragments=%d fragstotal=%d fragsize=%d bytes=%d", name, bi.fragments,
	    bi.fragstotal, bi.fragsize, bi.bytes);
	STATUS(rc);
}

static void
dsp_requests(int fd)
{
	int rc, v;
	oss_audioinfo ai;
	audio_errinfo ei;

	INT(fd, SNDCTL_DSP_GETFMTS, 0);
	INT(fd, SNDCTL_DSP_GETCAPS, 0);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_QUERY);
	INT(fd, SOUND_PCM_READ_BITS, 0);
	INT(fd, SOUND_PCM_READ_RATE, 0);
	INT(fd, SOUND_PCM_READ_CHANNELS, 0);
	INT(fd, SNDCTL_DSP_SPEED, 44100);
	INT(fd, SNDCTL_DSP_SPEED, 48000);
	INT(fd, SNDCTL_DSP_SPEED, 1);
	INT(fd, SNDCTL_DSP_SPEED, 1000000);
	INT(fd, SNDCTL_DSP_SPEED, 0);
	INT(fd, SNDCTL_DSP_SPEED, -1);
	INT(fd, SNDCTL_DSP_SPEED, 48000);
	INT(fd, SNDCTL_DSP_CHANNELS, 0);
	INT(fd, SNDCTL_DSP_CHANNELS, 1);
	INT(fd, SNDCTL_DSP_CHANNELS, 2);
	INT(fd, SNDCTL_DSP_CHANNELS, 3);
	INT(fd, SNDCTL_DSP_CHANNELS, 8);
	INT(fd, SNDCTL_DSP_CHANNELS, 100);
	INT(fd, SNDCTL_DSP_CHANNELS, -1);
	INT(fd, SNDCTL_DSP_CHANNELS, 2);
	INT(fd, SNDCTL_DSP_STEREO, 0);
	INT(fd, SNDCTL_DSP_STEREO, 1);
	INT(fd, SNDCTL_DSP_STEREO, 2);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_U8);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_S8);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_S32_LE);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_S24_LE);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_F32_LE);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_S16_BE);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_MU_LAW);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_A_LAW);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_AC3);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE | AFMT_U8);
	INT(fd, SNDCTL_DSP_SETFMT, 0x40000000);
	INT(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE);
	INT(fd, SNDCTL_DSP_GETBLKSIZE, 0);
	INT(fd, SNDCTL_DSP_SETBLKSIZE, 4096);
	INT(fd, SNDCTL_DSP_GETBLKSIZE, 0);
	INT(fd, SNDCTL_DSP_SETFRAGMENT, 0x0004000b);
	INT(fd, SNDCTL_DSP_SETFRAGMENT, 0x7fff0001);
	INT(fd, SNDCTL_DSP_SETFRAGMENT, 0);
	INT(fd, SNDCTL_DSP_GETBLKSIZE, 0);
	INT(fd, SNDCTL_DSP_SUBDIVIDE, 4);
	INT(fd, SNDCTL_DSP_POLICY, 5);
	INT(fd, SNDCTL_DSP_POLICY, 10);
	INT(fd, SNDCTL_DSP_POLICY, -1);
	INT(fd, SNDCTL_DSP_GETBLKSIZE, 0);
	space(fd, SNDCTL_DSP_GETOSPACE, "SNDCTL_DSP_GETOSPACE");
	space(fd, SNDCTL_DSP_GETISPACE, "SNDCTL_DSP_GETISPACE");
	INT(fd, SNDCTL_DSP_GETTRIGGER, 0);
	INT(fd, SNDCTL_DSP_SETTRIGGER, 0);
	INT(fd, SNDCTL_DSP_GETTRIGGER, 0);
	INT(fd, SNDCTL_DSP_SETTRIGGER, PCM_ENABLE_OUTPUT);
	INT(fd, SNDCTL_DSP_GETTRIGGER, 0);
	INT(fd, SNDCTL_DSP_SETTRIGGER, 0);
	INT(fd, SNDCTL_DSP_SETTRIGGER, 0x7fffffff);
	INT(fd, SNDCTL_DSP_SETTRIGGER, 0);
	INTQ(fd, SNDCTL_DSP_GETODELAY, 0);
	INTQ(fd, SNDCTL_DSP_GETOPTR, 0);
	INTQ(fd, SNDCTL_DSP_GETIPTR, 0);
	INT(fd, SNDCTL_DSP_GETPLAYVOL, 0);
	INT(fd, SNDCTL_DSP_SETPLAYVOL, 0x2828);
	INT(fd, SNDCTL_DSP_GETPLAYVOL, 0);
	INT(fd, SNDCTL_DSP_SETPLAYVOL, 0x6464);
	INT(fd, SNDCTL_DSP_GETRECVOL, 0);
	INT(fd, SNDCTL_DSP_SETRECVOL, 0x3232);
	INT(fd, SNDCTL_DSP_GETRECVOL, 0);
	INT(fd, SNDCTL_DSP_GETCHANNELMASK, 0);
	INT(fd, SNDCTL_DSP_BIND_CHANNEL, 0);
	INT(fd, SNDCTL_DSP_COOKEDMODE, 1);
	INT(fd, SNDCTL_DSP_COOKEDMODE, 0);
	INT(fd, SNDCTL_DSP_LOW_WATER, 1);
	{
		unsigned long long order = 0;

		rc = ioctl(fd, SNDCTL_DSP_GET_CHNORDER, &order);
		printf("%-28s order=%#llx", "SNDCTL_DSP_GET_CHNORDER", order);
		STATUS(rc);
		order = CHID_L | (CHID_R << 4);
		rc = ioctl(fd, SNDCTL_DSP_SET_CHNORDER, &order);
		printf("%-28s order=%#llx", "SNDCTL_DSP_SET_CHNORDER", order);
		STATUS(rc);
	}
	INT(fd, SNDCTL_DSP_GET_RECSRC, 0);
	INT(fd, SNDCTL_DSP_GET_PLAYTGT, 0);
	INT(fd, SNDCTL_DSP_SETDUPLEX, 0);
	NOARG(fd, SNDCTL_DSP_SETDUPLEX);
	NOARG(fd, SNDCTL_DSP_POST);
	NOARG(fd, SNDCTL_DSP_SYNC);
	NOARG(fd, SNDCTL_DSP_SILENCE);
	NOARG(fd, SNDCTL_DSP_SKIP);
	NOARG(fd, SNDCTL_DSP_HALT_INPUT);
	NOARG(fd, SNDCTL_DSP_HALT_OUTPUT);
	NOARG(fd, SNDCTL_DSP_HALT);
	NOARG(fd, SNDCTL_DSP_NONBLOCK);
	memset(&ei, 0, sizeof(ei));
	rc = ioctl(fd, SNDCTL_DSP_GETERROR, &ei);
	printf("%-28s play_underruns=%d rec_overruns=%d play_ptradjust=%d rec_ptradjust=%d", "SNDCTL_DSP_GETERROR",
	    ei.play_underruns, ei.rec_overruns, ei.play_ptradjust, ei.rec_ptradjust);
	STATUS(rc);
	memset(&ai, 0, sizeof(ai));
	ai.dev = -1;
	rc = ioctl(fd, SNDCTL_AUDIOINFO, &ai);
	printf("%-28s dev=%d name=\"%s\" caps=%#x iformats=%#x oformats=%#x card=%d port=%d mixer_dev=%d "
	    "legacy=%d enabled=%d min_rate=%d max_rate=%d min_ch=%d max_ch=%d binding=%d handle=\"%s\" "
	    "nrates=%u devnode=\"%s\"",
	    "SNDCTL_AUDIOINFO(-1)", ai.dev, ai.name, ai.caps, ai.iformats, ai.oformats, ai.card_number,
	    ai.port_number, ai.mixer_dev, ai.legacy_device, ai.enabled, ai.min_rate, ai.max_rate,
	    ai.min_channels, ai.max_channels, ai.binding, ai.handle, ai.nrates, ai.devnode);
	STATUS(rc);
	memset(&ai, 0, sizeof(ai));
	ai.dev = 9999;
	rc = ioctl(fd, SNDCTL_AUDIOINFO, &ai);
	printf("%-28s dev=%d", "SNDCTL_AUDIOINFO(9999)", ai.dev);
	STATUS(rc);
	memset(&ai, 0, sizeof(ai));
	ai.dev = -1;
	rc = ioctl(fd, SNDCTL_ENGINEINFO, &ai);
	printf("%-28s dev=%d name=\"%s\" caps=%#x devnode=\"%s\"", "SNDCTL_ENGINEINFO(-1)", ai.dev,
	    ai.name, ai.caps, ai.devnode);
	STATUS(rc);
	memset(&ai, 0, sizeof(ai));
	ai.dev = -1;
	rc = ioctl(fd, SNDCTL_AUDIOINFO_EX, &ai);
	printf("%-28s dev=%d name=\"%s\"", "SNDCTL_AUDIOINFO_EX(-1)", ai.dev, ai.name);
	STATUS(rc);
	v = 0;
	rc = ioctl(fd, 0x80045000 | 'P' << 8 | 0x7f, &v);
	printf("%-28s", "an unknown request");
	STATUS(rc);
}

static void
info_requests(int fd, const char *via)
{
	oss_sysinfo si;
	oss_card_info ci;
	oss_mixerinfo mi;
	mixer_info old;
	int rc, v;

	printf("# via %s\n", via);
	memset(&si, 0, sizeof(si));
	rc = ioctl(fd, SNDCTL_SYSINFO, &si);
	printf("%-28s product=\"%s\" version=\"%s\" versionnum=%#x options=\"%s\" numaudios=%d "
	    "numsynths=%d nummidis=%d numtimers=%d nummixers=%d numcards=%d numaudioengines=%d "
	    "license=\"%s\"", "SNDCTL_SYSINFO", si.product, si.version, si.versionnum, si.options,
	    si.numaudios, si.numsynths, si.nummidis, si.numtimers, si.nummixers, si.numcards,
	    si.numaudioengines, si.license);
	STATUS(rc);
	INT(fd, OSS_GETVERSION, 0);
	memset(&ci, 0, sizeof(ci));
	ci.card = -1;
	rc = ioctl(fd, SNDCTL_CARDINFO, &ci);
	printf("%-28s card=%d shortname=\"%s\" longname=\"%s\" flags=%#x hw_info=\"%s\"",
	    "SNDCTL_CARDINFO(-1)", ci.card, ci.shortname, ci.longname, ci.flags, ci.hw_info);
	STATUS(rc);
	memset(&ci, 0, sizeof(ci));
	ci.card = 9999;
	rc = ioctl(fd, SNDCTL_CARDINFO, &ci);
	printf("%-28s", "SNDCTL_CARDINFO(9999)");
	STATUS(rc);
	memset(&mi, 0, sizeof(mi));
	mi.dev = -1;
	rc = ioctl(fd, SNDCTL_MIXERINFO, &mi);
	printf("%-28s dev=%d name=\"%s\" enabled=%d caps=%#x nrext=%d handle=\"%s\" card=%d "
	    "legacy=%d", "SNDCTL_MIXERINFO(-1)", mi.dev, mi.name, mi.enabled, mi.caps, mi.nrext,
	    mi.handle, mi.card_number, mi.legacy_device);
	STATUS(rc);
	memset(&mi, 0, sizeof(mi));
	mi.dev = 9999;
	rc = ioctl(fd, SNDCTL_MIXERINFO, &mi);
	printf("%-28s", "SNDCTL_MIXERINFO(9999)");
	STATUS(rc);
	memset(&old, 0, sizeof(old));
	rc = ioctl(fd, SOUND_MIXER_INFO, &old);
	printf("%-28s id=\"%s\" name=\"%s\"", "SOUND_MIXER_INFO", old.id, old.name);
	STATUS(rc);
	v = 0;
	(void)v;
}

static const char *const mixer_names[SOUND_MIXER_NRDEVICES] = SOUND_DEVICE_NAMES;

static void
mixer_requests(int fd)
{
	int i, rc, v;

	INT(fd, SOUND_MIXER_READ_DEVMASK, 0);
	INT(fd, SOUND_MIXER_READ_RECMASK, 0);
	INT(fd, SOUND_MIXER_READ_STEREODEVS, 0);
	INT(fd, SOUND_MIXER_READ_CAPS, 0);
	INT(fd, SOUND_MIXER_READ_RECSRC, 0);
	INT(fd, SOUND_MIXER_READ_MUTE, 0);
	INT(fd, SOUND_MIXER_READ_ENHANCE, 0);
	INT(fd, SOUND_MIXER_READ_LOUD, 0);
	for (i = 0; i < SOUND_MIXER_NRDEVICES; i++) {
		v = 0;
		rc = ioctl(fd, MIXER_READ(i), &v);
		printf("MIXER_READ(%-9s)       value=%#06x (left %d right %d)", mixer_names[i], v & 0xffff,
		    v & 0xff, (v >> 8) & 0xff);
		STATUS(rc);
	}
	INT(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0x3232);
	INT(fd, MIXER_READ(SOUND_MIXER_VOLUME), 0);
	INT(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0x6400);
	INT(fd, MIXER_READ(SOUND_MIXER_VOLUME), 0);
	INT(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0xffff);
	INT(fd, MIXER_READ(SOUND_MIXER_VOLUME), 0);
	INT(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0x0000);
	INT(fd, MIXER_READ(SOUND_MIXER_VOLUME), 0);
	INT(fd, MIXER_WRITE(SOUND_MIXER_VOLUME), 0x3232);
	INT(fd, MIXER_WRITE(SOUND_MIXER_PCM), 0x1e28);
	INT(fd, MIXER_READ(SOUND_MIXER_PCM), 0);
	INT(fd, MIXER_WRITE(SOUND_MIXER_BASS), 0x1e28);
	INT(fd, MIXER_READ(SOUND_MIXER_BASS), 0);
	INT(fd, MIXER_WRITE(SOUND_MIXER_MIC), 0x1e1e);
	INT(fd, MIXER_READ(SOUND_MIXER_MIC), 0);
	INT(fd, SOUND_MIXER_WRITE_RECSRC, 0);
	INT(fd, SOUND_MIXER_READ_RECSRC, 0);
	INT(fd, SOUND_MIXER_WRITE_RECSRC, SOUND_MASK_MIC);
	INT(fd, SOUND_MIXER_READ_RECSRC, 0);
	INT(fd, SOUND_MIXER_WRITE_RECSRC, SOUND_MASK_LINE | SOUND_MASK_MIC);
	INT(fd, SOUND_MIXER_READ_RECSRC, 0);
	INT(fd, SOUND_MIXER_WRITE_RECSRC, SOUND_MASK_VOLUME);
	INT(fd, SOUND_MIXER_READ_RECSRC, 0);
	INT(fd, SOUND_MIXER_WRITE_MUTE, SOUND_MASK_PCM);
	INT(fd, SOUND_MIXER_READ_MUTE, 0);
	INT(fd, SOUND_MIXER_WRITE_MUTE, 0);
	INT(fd, SOUND_MIXER_READ_MUTE, 0);
	INT(fd, SOUND_MIXER_WRITE_ENHANCE, 1);
	INT(fd, SOUND_MIXER_WRITE_LOUD, 1);
	INT(fd, MIXER_READ(SOUND_MIXER_NRDEVICES), 0);
	INT(fd, MIXER_WRITE(SOUND_MIXER_NRDEVICES), 0x1010);
	INT(fd, MIXER_READ(31), 0);
}

static void
file_operations(void)
{
	char buf[4096];
	struct pollfd pfd;
	ssize_t n;
	int fd, rc;

	memset(buf, 0, sizeof(buf));
	/* Modes of open. */
	fd = opened(dsp_path, O_WRONLY, "O_WRONLY");
	if (fd >= 0) {
		INT(fd, SNDCTL_DSP_GETCAPS, 0);
		n = read(fd, buf, 16);
		printf("read on a play-only fd         n=%zd errno=%d (%s)\n", n, n < 0 ? errno : 0,
		    n < 0 ? strerror(errno) : "");
		INT(fd, SNDCTL_DSP_GETISPACE, 0);
		close(fd);
	}
	fd = opened(dsp_path, O_RDONLY, "O_RDONLY");
	if (fd >= 0) {
		INT(fd, SNDCTL_DSP_GETCAPS, 0);
		n = write(fd, buf, 16);
		printf("write on a record-only fd      n=%zd errno=%d (%s)\n", n, n < 0 ? errno : 0,
		    n < 0 ? strerror(errno) : "");
		close(fd);
	}
	fd = opened(dsp_path, O_RDWR, "O_RDWR");
	if (fd >= 0) {
		/* Writes before any setup: sizes. */
		n = write(fd, buf, 0);
		printf("write 0 bytes                  n=%zd errno=%d (%s)\n", n, n < 0 ? errno : 0,
		    n < 0 ? strerror(errno) : "");
		INT(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE);
		INT(fd, SNDCTL_DSP_CHANNELS, 2);
		INT(fd, SNDCTL_DSP_SPEED, 48000);
		n = write(fd, buf, 1);
		printf("write 1 byte (a frame is 4)    n=%zd errno=%d (%s)\n", n, n < 0 ? errno : 0,
		    n < 0 ? strerror(errno) : "");
		n = write(fd, buf, 3);
		printf("write 3 bytes                  n=%zd errno=%d (%s)\n", n, n < 0 ? errno : 0,
		    n < 0 ? strerror(errno) : "");
		n = write(fd, buf, 4096);
		printf("write 4096 bytes of silence    n=%zd errno=%d (%s)\n", n, n < 0 ? errno : 0,
		    n < 0 ? strerror(errno) : "");
		/* A format change once the channel has started: allowed or not. */
		INT(fd, SNDCTL_DSP_SETFMT, AFMT_U8);
		INT(fd, SNDCTL_DSP_SPEED, 22050);
		rc = ioctl(fd, SNDCTL_DSP_SYNC);
		printf("%-28s", "SNDCTL_DSP_SYNC after write");
		STATUS(rc);
		INT(fd, SNDCTL_DSP_SETFMT, AFMT_S16_LE);
		INT(fd, SNDCTL_DSP_SPEED, 48000);
		/* Poll and nonblocking read: the status only. */
		fcntl(fd, F_SETFL, O_NONBLOCK);
		pfd.fd = fd;
		pfd.events = POLLOUT | POLLIN;
		rc = poll(&pfd, 1, 0);
		printf("poll(POLLIN|POLLOUT, 0) with the channel writable rc=%d out=%d\n", rc,
		    (pfd.revents & POLLOUT) != 0);
		n = read(fd, buf, 4096);
		printf("nonblocking read, not started  n=%zd errno=%d (%s)\n", n, n < 0 ? errno : 0,
		    n < 0 ? strerror(errno) : "");
		close(fd);
	}
	/* A second open while the first is held. */
	{
		int a = opened(dsp_path, O_WRONLY, "first of two O_WRONLY");
		int b = opened(dsp_path, O_WRONLY, "second of two O_WRONLY");
		int c = opened(dsp_path, O_RDWR | O_EXCL, "O_RDWR|O_EXCL while open");

		(void)c;
		if (b >= 0)
			close(b);
		if (a >= 0)
			close(a);
		if (c >= 0)
			close(c);
	}
	fd = opened("/dev/dsp99", O_RDWR, "a unit that does not exist");
	if (fd >= 0)
		close(fd);
	fd = opened("/dev/mixer99", O_RDWR, "a mixer that does not exist");
	if (fd >= 0)
		close(fd);
	fd = opened("/dev/sndstat", O_WRONLY, "sndstat for writing");
	if (fd >= 0)
		close(fd);
	fd = opened("/dev/sndstat", O_RDONLY, "sndstat for reading");
	if (fd >= 0) {
		struct stat sb;

		rc = fstat(fd, &sb);
		printf("fstat /dev/sndstat             rc=%d mode=%o\n", rc, sb.st_mode & 07777);
		n = lseek(fd, 0, SEEK_END);
		printf("lseek end of sndstat           n=%zd\n", n);
		close(fd);
	}
	{
		struct stat sb;

		rc = stat(dsp_path, &sb);
		printf("stat %-26s rc=%d mode=%o\n", dsp_path, rc, sb.st_mode & 07777);
		rc = stat(mixer_path, &sb);
		printf("stat %-26s rc=%d mode=%o\n", mixer_path, rc, sb.st_mode & 07777);
	}
}

int
main(int argc, char **argv)
{
	int fd;

	setvbuf(stdout, NULL, _IOLBF, 0);
	if (argc > 1)
		dsp_path = argv[1];
	if (argc > 2)
		mixer_path = argv[2];
	section("file operations");
	file_operations();
	section("requests on the dsp node");
	fd = opened(dsp_path, O_RDWR, "O_RDWR");
	if (fd >= 0) {
		dsp_requests(fd);
		info_requests(fd, "the dsp node");
		close(fd);
	}
	section("requests on the mixer node");
	fd = opened(mixer_path, O_RDWR, "O_RDWR");
	if (fd >= 0) {
		mixer_requests(fd);
		info_requests(fd, "the mixer node");
		close(fd);
	}
	printf("\nsoundreq: done\n");
	return (0);
}
