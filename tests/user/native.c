/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * native: the sound engine's native interface, /dev/sound (docs/AUDIO.md stage A3). Runs only in
 * the audio boot cases that set `abyss.test.native` (the HD Audio codec is pcm0; this loads
 * snd_dummy as pcm1). Four things are checked, each of which the exit criterion names:
 *
 *  1. A client plays on pcm0 with one kevent wait per cycle and no other system call, taking
 *     time from the stream page; the signal is the one hda.c plays (the run checks the file QEMU
 *     writes), and a tap on pcm0 holds exactly the frames pcm0 was given.
 *  2. A second descriptor sets the first client's gain, and the tap shows it.
 *  3. The second descriptor moves the first client to pcm1 and back; the frame that follows the
 *     last one on pcm0 is the first on pcm1.
 *  4. Detaching pcm0 under playback moves the client, and the tap that was on pcm0, to pcm1,
 *     with no frame lost or repeated.
 */

#include <sys/types.h>
#include <sys/event.h>
#include <sys/kenv.h>
#include <kenv.h>
#include <sys/ioctl.h>
#include <sys/linker.h>
#include <sys/mman.h>
#include <sys/ktrace.h>
#include <sys/syscall.h>
#include <sys/soundcard.h>
#include <sys/sysctl.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <sys/bus.h>

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "../../sys/sound/include/abyss_sound.h"

static int failed;

#define	CHECK(cond, ...) do {						\
	if (!(cond)) {							\
		printf("native: line %d: %s: ", __LINE__, #cond);	\
		printf("" __VA_ARGS__);					\
		printf(" (errno %d)\n", errno);				\
		failed++;						\
	}								\
} while (0)

static const int16_t tone[48] = {
	0, 1044, 2071, 3061, 4000, 4870, 5657, 6347, 6928, 7391, 7727, 7932, 8000, 7932, 7727, 7391,
	6928, 6347, 5657, 4870, 4000, 3061, 2071, 1044, 0, -1044, -2071, -3061, -4000, -4870, -5657,
	-6347, -6928, -7391, -7727, -7932, -8000, -7932, -7727, -7391, -6928, -6347, -5657, -4870,
	-4000, -3061, -2071, -1044,
};

/* The signal, by frame: silence, a marker, a tone, a level, then a ramp that never repeats. */
#define	GAP		9600
#define	MARKER		8
#define	TONE_FRAMES	38400
#define	LEVEL		9600
#define	T_MARKER	GAP
#define	T_TONE		(GAP + MARKER)
#define	T_LEVEL		(T_TONE + TONE_FRAMES)
#define	T_RAMP		(T_LEVEL + LEVEL)
#define	LEVEL_VALUE	30000

static void
frame(uint64_t n, int16_t *l, int16_t *r)
{
	if (n < T_MARKER) {
		*l = *r = 0;
	} else if (n < T_TONE) {
		*l = 20000;
		*r = -20000;
	} else if (n < T_LEVEL) {
		uint64_t k = n - T_TONE;

		*l = 2 * tone[k % 48];
		*r = tone[(2 * k) % 48];
	} else if (n < T_RAMP) {
		*l = *r = LEVEL_VALUE;
	} else {
		*l = *r = (int16_t)(-100 - (int)((n - T_RAMP) % 20000));
	}
}

struct client {
	int		fd;
	uint8_t		*map;
	size_t		bytes;
	uint64_t	id;
	uint64_t	ring;
	uint64_t	period;
	uint64_t	sent;	/* frames written */
	int		kq;
};

static uint64_t
word(struct client *c, size_t off)
{
	return (__atomic_load_n((volatile uint64_t *)(c->map + off), __ATOMIC_ACQUIRE));
}

/* One consistent read of a stream page word. */
static uint64_t
page(struct client *c, size_t off)
{
	uint64_t s0, v;

	do {
		s0 = word(c, STREAM_SEQ);
		v = word(c, off);
	} while ((s0 & 1) != 0 || s0 != word(c, STREAM_SEQ));
	return (v);
}

static int
open_client(struct client *c, uint32_t kind, int device, uint32_t ring, uint32_t period)
{
	struct snd_create cr;
	struct kevent ev;

	memset(c, 0, sizeof(*c));
	c->fd = open("/dev/sound", O_RDWR);
	if (c->fd < 0)
		return (-1);
	memset(&cr, 0, sizeof(cr));
	cr.kind = kind;
	cr.device = device;
	cr.afmt = AFMT_S16_LE;
	cr.channels = 2;
	cr.rate = 48000;
	cr.ring_frames = ring;
	cr.period_frames = period;
	if (ioctl(c->fd, SNDIOC_CREATE, &cr) != 0)
		return (-1);
	c->id = cr.id;
	c->bytes = cr.block_bytes;
	c->ring = ring;
	c->period = period;
	c->map = mmap(NULL, c->bytes, PROT_READ | PROT_WRITE, MAP_SHARED, c->fd, 0);
	if (c->map == MAP_FAILED)
		return (-1);
	c->kq = kqueue();
	EV_SET(&ev, c->fd, kind == SND_KIND_PLAY ? EVFILT_WRITE : EVFILT_READ, EV_ADD, 0, 0, NULL);
	if (c->kq < 0 || kevent(c->kq, &ev, 1, NULL, 0, NULL) != 0)
		return (-1);
	return (0);
}

/* The one wait of a cycle. */
static int
wait_cycle(struct client *c)
{
	struct kevent ev;
	struct timespec to = { 3, 0 };

	return (kevent(c->kq, NULL, 0, &ev, 1, &to));
}

/* Writes frames of the signal into the ring up to the room there is, then publishes. */
static void
feed(struct client *c, uint64_t until)
{
	uint64_t pos = page(c, STREAM_POSITION);
	uint64_t room = c->ring - (c->sent - pos);
	int16_t *ring = (int16_t *)(c->map + RING_OFFSET);

	if (c->sent < pos)
		room = c->ring;
	while (room > 0 && c->sent < until) {
		int16_t l, r;
		uint64_t at = c->sent % c->ring;

		frame(c->sent, &l, &r);
		ring[2 * at] = l;
		ring[2 * at + 1] = r;
		c->sent++;
		room--;
	}
	__atomic_store_n((volatile uint64_t *)(c->map + CLIENT_PAGE), c->sent, __ATOMIC_RELEASE);
}

/* Plays until the engine's position reaches `target` frames; the frames written stop at `until`. */
static int
play_to(struct client *c, uint64_t target, uint64_t until)
{
	while (page(c, STREAM_POSITION) < target) {
		if (wait_cycle(c) < 0)
			return (-1);
		feed(c, until);
	}
	return (0);
}

static int
is_native(void)
{
	char buf[16];

	return (kenv(KENV_GET, "abyss.test.native", buf, sizeof(buf)) >= 0);
}

static int
has_analog(void)
{
	char buf[1024];
	int fd;
	ssize_t n;

	fd = open("/dev/sndstat", O_RDONLY);
	if (fd < 0)
		return (0);
	n = read(fd, buf, sizeof(buf) - 1);
	close(fd);
	if (n <= 0)
		return (0);
	buf[n] = '\0';
	return (strstr(buf, "(Analog)") != NULL);
}

static void
level(int mixer, unsigned long req, int percent)
{
	int v = percent | percent << 8;

	CHECK(ioctl(mixer, req, &v) == 0, "mixer level");
}

/*
 * The system calls the process makes between `trace_begin` and `trace_end`, from ktrace(2): how
 * many, and how many of them are kevent(2) (the wait of a cycle).
 */
#define	TRACE_FILE	"/tmp/native.ktr"
static pid_t me;

static void
trace_begin(void)
{
	int fd;

	unlink(TRACE_FILE);
	/* ktrace(2) takes a file that exists, as ktrace(1) makes it. */
	fd = open(TRACE_FILE, O_RDWR | O_CREAT | O_TRUNC, 0600);
	CHECK(fd >= 0, "make the trace file");
	close(fd);
	CHECK(ktrace(TRACE_FILE, KTROP_SET, KTRFAC_SYSCALL, me) == 0, "ktrace on");
}

static void
trace_end(unsigned *total, unsigned *kevents)
{
	struct ktr_header h;
	int fd;

	CHECK(ktrace(TRACE_FILE, KTROP_CLEAR, KTRFAC_SYSCALL, me) == 0, "ktrace off");
	*total = *kevents = 0;
	fd = open(TRACE_FILE, O_RDONLY);
	CHECK(fd >= 0, "open the trace");
	while (fd >= 0 && read(fd, &h, sizeof(h)) == (ssize_t)sizeof(h)) {
		char *body = malloc(h.ktr_len > 0 ? (size_t)h.ktr_len : 1);

		if (body == NULL || read(fd, body, (size_t)h.ktr_len) != h.ktr_len) {
			free(body);
			break;
		}
		if ((h.ktr_type & 0xff) == KTR_SYSCALL) {
			struct ktr_syscall *sc = (struct ktr_syscall *)body;

			/* The call that turns tracing off is the trace's own. */
			if (sc->ktr_code == SYS_ktrace) {
				free(body);
				continue;
			}
			(*total)++;
			if (sc->ktr_code == SYS_kevent)
				(*kevents)++;
		}
		free(body);
	}
	if (fd >= 0)
		close(fd);
	unlink(TRACE_FILE);
}

/* The tap's frame `n` (the tap's ring holds `ring` frames; `n` is a frame number since it began). */
/* The sample after `v` in the ramp, which wraps. */
static int16_t
ramp_next(int16_t v)
{
	return (v == -100 - 19999 ? -100 : (int16_t)(v - 1));
}

static void
tap_frame(struct client *t, uint64_t n, int16_t *l, int16_t *r)
{
	int16_t *ring = (int16_t *)(t->map + RING_OFFSET);

	*l = ring[2 * (n % t->ring)];
	*r = ring[2 * (n % t->ring) + 1];
}

/* The first and last frame number of the tap that carry ramp samples: index of ramp value v. */
static int
find_ramp(struct client *t, uint64_t have, uint64_t *first, uint64_t *last, int16_t *firstv,
    int16_t *lastv)
{
	uint64_t n;
	int found = 0;

	/* A ring that has wrapped holds only its last `ring` frames. */
	for (n = have > t->ring ? have - t->ring : 0; n < have; n++) {
		int16_t l, r;

		tap_frame(t, n, &l, &r);
		if (l <= -100 && l == r) {
			if (!found) {
				*first = n;
				*firstv = l;
				found = 1;
			}
			*last = n;
			*lastv = l;
		}
	}
	return (found);
}

int
main(void)
{
	struct client a, tap0, tap0b, tap1;
	struct snd_gain g;
	struct snd_move mv;
	struct snd_list list;
	struct snd_entry *e;
	int ctl, mixer, i, dummy, devctl;
	unsigned traced, kevents;
	uint64_t cycles0, cycles1, waits, pos;

	if (!is_native() || !has_analog())
		return (0);
	me = getpid();
	dummy = kldload("snd_dummy");
	CHECK(dummy >= 0, "kldload snd_dummy");
	for (i = 0; i < 200 && access("/dev/dsp1", F_OK) != 0; i++)
		usleep(10000);
	CHECK(access("/dev/dsp1", F_OK) == 0, "pcm1 is there");

	mixer = open("/dev/mixer0", O_RDWR);
	CHECK(mixer >= 0, "open mixer");
	level(mixer, SOUND_MIXER_WRITE_VOLUME, 100);
	level(mixer, SOUND_MIXER_WRITE_PCM, 100);
	close(mixer);
	/* The dummy device's own levels start lower: a tap is the mix after them. */
	mixer = open("/dev/mixer1", O_RDWR);
	CHECK(mixer >= 0, "open mixer1");
	level(mixer, SOUND_MIXER_WRITE_PCM, 100);
	close(mixer);

	/* A tap on pcm0 first, so that it holds every frame the device is given. */
	if (open_client(&tap0, SND_KIND_TAP, 0, 65536, 480) != 0) {
		CHECK(0, "tap on pcm0");
		return (1);
	}
	if (open_client(&a, SND_KIND_PLAY, 0, 4096, 480) != 0) {
		CHECK(0, "play on pcm0");
		return (1);
	}
	CHECK(word(&a, STREAM_MAGIC) == STREAM_MAGIC_VALUE, "stream page magic");
	CHECK(page(&a, STREAM_RING_FRAMES) == 4096, "ring frames in the page");
	CHECK(page(&a, STREAM_UNIT) == 0, "unit %llu", (unsigned long long)page(&a, STREAM_UNIT));
	if (ioctl(tap0.fd, SNDIOC_START) != 0 || ioctl(a.fd, SNDIOC_START) != 0)
		CHECK(0, "start");
	feed(&a, UINT64_MAX);

	/* 1. One wait a cycle, and nothing else, through the middle of the tone. */
	CHECK(play_to(&a, T_TONE + 8000, UINT64_MAX) == 0, "play to the tone");
	cycles0 = page(&a, STREAM_CYCLES);
	waits = 0;
	trace_begin();
	{
		uint64_t start = page(&a, STREAM_POSITION), t0 = page(&a, STREAM_DEVICE_TIME);
		uint64_t f0 = page(&a, STREAM_DEVICE_FRAMES);

		while (page(&a, STREAM_POSITION) < start + 16000) {
			if (wait_cycle(&a) < 0) {
				CHECK(0, "wait");
				break;
			}
			waits++;
			feed(&a, UINT64_MAX);
		}
		CHECK(page(&a, STREAM_DEVICE_TIME) > t0, "the device clock's time moves");
		CHECK(page(&a, STREAM_DEVICE_FRAMES) > f0, "the device clock's frames move");
		CHECK(page(&a, STREAM_DEADLINE) > page(&a, STREAM_DEVICE_TIME), "a deadline ahead");
	}
	trace_end(&traced, &kevents);
	cycles1 = page(&a, STREAM_CYCLES);
	CHECK(waits > 10, "only %llu waits", (unsigned long long)waits);
	/* Every system call in the window is a wait, and there is one per wait. */
	CHECK(traced == kevents && kevents == waits,
	    "%u system calls traced, %u of them kevent, for %llu waits", traced, kevents,
	    (unsigned long long)waits);
	printf("native: %llu waits, %u system calls traced (%u kevent), %llu engine cycles\n",
	    (unsigned long long)waits, traced, kevents, (unsigned long long)(cycles1 - cycles0));

	/* 2. A second descriptor sets the first client's gain. */
	ctl = open("/dev/sound", O_RDWR);
	CHECK(ctl >= 0, "open a control descriptor");
	CHECK(play_to(&a, T_LEVEL + 1000, UINT64_MAX) == 0, "play to the level");
	memset(&g, 0, sizeof(g));
	g.id = a.id;
	g.left = g.right = 50;
	CHECK(ioctl(ctl, SNDIOC_SET_GAIN, &g) == 0, "set another client's gain");
	memset(&list, 0, sizeof(list));
	CHECK(ioctl(ctl, SNDIOC_LIST, &list) == 0, "list");
	e = NULL;
	for (i = 0; i < (int)list.count; i++)
		if (list.entry[i].id == a.id)
			e = &list.entry[i];
	CHECK(e != NULL && e->left == 50 && e->right == 50 && e->unit == 0, "the list shows it");
	CHECK(page(&a, STREAM_GAIN) == (50 | 50 << 8), "the stream page shows it");
	/* The tap sees the half level before the segment is over. */
	CHECK(play_to(&a, T_RAMP - 200, UINT64_MAX) == 0, "play through the level");
	{
		uint64_t have = page(&tap0, STREAM_POSITION), n;
		int half = 0, full = 0;

		for (n = 0; n < have; n++) {
			int16_t l, r;

			tap_frame(&tap0, n, &l, &r);
			half += (l > 0 && l < LEVEL_VALUE && l == r);
			full += (l == LEVEL_VALUE && l == r);
		}
		CHECK(full > 0 && half > 0, "the tap sees the level at full (%d) and then reduced (%d)",
		    full, half);
	}
	/* The signal as played: the tap equals what the device was given, for the tone. */
	{
		uint64_t have = page(&tap0, STREAM_POSITION), n, mk = 0;
		int bad = 0, found = 0;

		for (n = 0; n + MARKER <= have; n++) {
			int16_t l, r;

			tap_frame(&tap0, n, &l, &r);
			if (l == 20000 && r == -20000) {
				mk = n;
				found = 1;
				break;
			}
		}
		CHECK(found, "the marker is in the tap");
		for (n = 0; found && n < TONE_FRAMES; n++) {
			int16_t l, r, el, er;

			tap_frame(&tap0, mk + MARKER + n, &l, &r);
			frame(T_TONE + n, &el, &er);
			/* Exact: the mix at unity gain is the program's samples. */
			if (l != el || r != er)
				bad++;
		}
		CHECK(bad == 0, "%d frames of the tone differ in the tap", bad);
		printf("native: the tap holds the marker at frame %llu and %d frames of tone, "
		    "%d differing from what was played\n", (unsigned long long)mk, TONE_FRAMES, bad);
	}
	g.left = g.right = 100;
	CHECK(ioctl(ctl, SNDIOC_SET_GAIN, &g) == 0, "gain back");
	/* Another user may not touch the stream, nor tap the mix. */
	{
		pid_t pid = fork();
		int status = 0;

		if (pid == 0) {
			struct snd_create cr;
			int fd;

			if (setuid(65534) != 0)
				_exit(10);
			fd = open("/dev/sound", O_RDWR);
			if (fd < 0)
				_exit(11);
			g.left = g.right = 1;
			if (ioctl(fd, SNDIOC_SET_GAIN, &g) == 0 || errno != EPERM)
				_exit(12);
			memset(&cr, 0, sizeof(cr));
			cr.kind = SND_KIND_TAP;
			cr.device = 0;
			cr.afmt = AFMT_S16_LE;
			cr.channels = 2;
			cr.rate = 48000;
			cr.ring_frames = 4096;
			cr.period_frames = 480;
			if (ioctl(fd, SNDIOC_CREATE, &cr) == 0 || errno != EPERM)
				_exit(13);
			cr.kind = SND_KIND_PLAY;
			if (ioctl(fd, SNDIOC_CREATE, &cr) != 0)
				_exit(14);
			_exit(0);
		}
		CHECK(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
		    WEXITSTATUS(status) == 0, "another user: status %#x", status);
	}
	ioctl(tap0.fd, SNDIOC_STOP);

	/* 3. Moving: a tap on each device, then the move there and back. */
	CHECK(play_to(&a, T_RAMP + 1000, UINT64_MAX) == 0, "play into the ramp");
	if (open_client(&tap0b, SND_KIND_TAP, 0, 65536, 480) != 0 ||
	    open_client(&tap1, SND_KIND_TAP, 1, 65536, 480) != 0) {
		CHECK(0, "taps for the move");
		return (1);
	}
	ioctl(tap0b.fd, SNDIOC_START);
	ioctl(tap1.fd, SNDIOC_START);
	CHECK(play_to(&a, page(&a, STREAM_POSITION) + 4000, UINT64_MAX) == 0, "play on pcm0");
	memset(&mv, 0, sizeof(mv));
	mv.id = a.id;
	mv.device = 1;
	CHECK(ioctl(ctl, SNDIOC_MOVE, &mv) == 0, "move another client to pcm1");
	CHECK(page(&a, STREAM_UNIT) == 1, "the page says pcm1");
	CHECK(play_to(&a, page(&a, STREAM_POSITION) + 4000, UINT64_MAX) == 0, "play on pcm1");
	{
		uint64_t f0, l0, f1, l1;
		int16_t fv0, lv0, fv1, lv1;
		int a0 = find_ramp(&tap0b, page(&tap0b, STREAM_POSITION), &f0, &l0, &fv0, &lv0);
		int a1 = find_ramp(&tap1, page(&tap1, STREAM_POSITION), &f1, &l1, &fv1, &lv1);

		printf("native: moved at a sample: pcm0 ended at %d, pcm1 began at %d\n", lv0, fv1);
		CHECK(a0 && a1, "ramp on both devices");
		CHECK(a0 && a1 && fv1 == ramp_next(lv0),
		    "the next sample: pcm0 ended at %d, pcm1 began at %d", lv0, fv1);
		CHECK(a1 && l1 - f1 + 1 >= 1000, "pcm1 played %llu frames",
		    (unsigned long long)(l1 - f1 + 1));
	}
	mv.device = 0;
	CHECK(ioctl(ctl, SNDIOC_MOVE, &mv) == 0, "move it back to pcm0");
	CHECK(page(&a, STREAM_UNIT) == 0, "the page says pcm0");
	ioctl(tap0b.fd, SNDIOC_STOP);
	ioctl(tap1.fd, SNDIOC_STOP);
	close(tap0b.fd);
	close(tap1.fd);

	/* 4. Detach pcm0 under playback: the client and a tap on it go to pcm1. */
	if (open_client(&tap0b, SND_KIND_TAP, 0, 65536, 480) != 0) {
		CHECK(0, "tap for the detach");
		return (1);
	}
	ioctl(tap0b.fd, SNDIOC_START);
	CHECK(play_to(&a, page(&a, STREAM_POSITION) + 4000, UINT64_MAX) == 0, "play before detach");
	pos = page(&tap0b, STREAM_POSITION);
	CHECK(pos > 0, "tap frames before detach");
	{
		struct devreq req;

		devctl = open("/dev/devctl2", O_RDWR);
		CHECK(devctl >= 0, "open devctl2");
		memset(&req, 0, sizeof(req));
		strlcpy(req.dr_name, "pcm0", sizeof(req.dr_name));
		CHECK(ioctl(devctl, DEV_DETACH, &req) == 0, "detach pcm0");
	}
	CHECK(page(&a, STREAM_UNIT) == 1, "the stream is on pcm%llu", (unsigned long long)page(&a, STREAM_UNIT));
	CHECK(play_to(&a, page(&a, STREAM_POSITION) + 4000, UINT64_MAX) == 0, "play on pcm1 after detach");
	memset(&list, 0, sizeof(list));
	CHECK(ioctl(ctl, SNDIOC_LIST, &list) == 0, "list after detach");
	for (i = 0; i < (int)list.count; i++)
		CHECK(list.entry[i].unit == 1, "stream %llu is on pcm%d",
		    (unsigned long long)list.entry[i].id, list.entry[i].unit);
	{
		uint64_t f, l, n, prev = 0;
		int16_t fv, lv, p = 0;
		int jumps = 0, have_prev = 0, silent = 0;

		CHECK(find_ramp(&tap0b, page(&tap0b, STREAM_POSITION), &f, &l, &fv, &lv),
		    "ramp in the tap");
		/* One tap held the ramp across the detach: every sample is the last minus one. */
		CHECK(l - f + 1 < tap0b.ring, "the ramp fits the tap's ring");
		for (n = f; n <= l; n++) {
			int16_t x, y;

			tap_frame(&tap0b, n, &x, &y);
			/*
			 * Silence is the engine's underrun (the client was busy in the detach for longer
			 * than its ring lasts): the mix is silent, and the ring loses nothing, so the
			 * next sample of the ramp must still be the one after the last.
			 */
			if (x == 0 && y == 0) {
				silent++;
				continue;
			}
			if (have_prev && ramp_next(p) != x) {
				jumps++;
				printf("native: jump at tap frame %llu (detach at %llu): %d then %d\n",
				    (unsigned long long)n, (unsigned long long)pos, p, x);
			}
			p = x;
			prev = n;
			have_prev = 1;
		}
		(void)prev;
		CHECK(jumps == 0, "the ramp jumps %d times across the detach", jumps);
		printf("native: the ramp is unbroken across the detach (%d silent frames of underrun)\n",
		    silent);
		CHECK(page(&tap0b, STREAM_POSITION) > pos + 2000, "the tap went on after the detach");
	}
	ioctl(a.fd, SNDIOC_STOP);
	close(a.fd);
	close(tap0b.fd);
	close(tap0.fd);
	close(ctl);
	if (dummy >= 0)
		kldunload(dummy);
	if (failed == 0)
		printf("native: ok\n");
	return (failed != 0);
}
