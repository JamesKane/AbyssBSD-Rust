/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * /dev/sound: the native interface of AbyssBSD's sound engine (docs/AUDIO.md section 6).
 *
 * open("/dev/sound") gives a descriptor with no stream. SNDIOC_CREATE makes it one: a block of
 * memory, which mmap(2) maps from offset 0 for `block_bytes`, holds
 *
 *	page 0		the stream page: words the engine writes (STREAM_*), under a sequence count;
 *	page 1		the client page: word 0 is the program's position in frames, which it writes;
 *	page 2 on	the ring: `ring_frames` frames in the stream's format.
 *
 * A playing program, once per wake: reads STREAM_POSITION (the frames the engine has taken),
 * writes frames into the ring from its own position up to the position plus `ring_frames`,
 * then stores its position in the client page with release ordering. It waits with kevent(2)
 * (EVFILT_WRITE, or EVFILT_READ for capture and taps), which fires when a period of frames is
 * due; no other system call is needed. The stream page's clock (STREAM_DEVICE_FRAMES at
 * STREAM_DEVICE_TIME, in the kernel's monotonic nanoseconds) says when each frame is heard.
 */
#ifndef ABYSS_SOUND_H
#define ABYSS_SOUND_H

#include <sys/types.h>
#include <sys/ioctl.h>

#include <stdint.h>

#define	SND_KIND_PLAY		0
#define	SND_KIND_CAPTURE	1
#define	SND_KIND_TAP		2	/* The device's mix: needs privilege. */

#define	SND_DEVICE_DEFAULT	(-1)

struct snd_create {
	uint32_t kind;
	int32_t	 device;		/* a pcm unit, or SND_DEVICE_DEFAULT */
	uint32_t afmt;			/* AFMT_S16_LE, ... (no channel bits) */
	uint32_t channels;
	uint32_t rate;
	uint32_t ring_frames;
	uint32_t period_frames;
	uint32_t reserved;		/* must be 0 */
	uint64_t id;			/* out */
	uint64_t block_bytes;		/* out: the size to mmap */
};

struct snd_gain {
	uint64_t id;			/* 0: this descriptor's stream */
	uint32_t left, right;		/* percent */
	uint32_t mute;
	uint32_t reserved;
};

struct snd_move {
	uint64_t id;			/* 0: this descriptor's stream */
	int32_t	 device;		/* a pcm unit, or SND_DEVICE_DEFAULT */
	uint32_t reserved;
};

struct snd_entry {
	uint64_t id;
	uint64_t owner;			/* jail in the high half, uid in the low */
	uint32_t kind;
	int32_t	 unit;			/* where it runs now; -1 orphaned */
	int32_t	 device;		/* what it asked for */
	uint32_t rate;
	uint32_t channels;
	uint32_t afmt;
	uint32_t running;
	uint32_t left, right;
	uint32_t mute;
	uint64_t position;
	uint64_t underruns;
	uint64_t overruns;
};

#define	SND_LIST_MAX	16
struct snd_list {
	uint32_t count;
	uint32_t reserved;
	struct snd_entry entry[SND_LIST_MAX];
};

#define	SNDIOC_CREATE	_IOWR('N', 1, struct snd_create)
#define	SNDIOC_START	_IO('N', 2)
#define	SNDIOC_STOP	_IO('N', 3)
#define	SNDIOC_DRAIN	_IO('N', 4)
#define	SNDIOC_SET_GAIN	_IOW('N', 5, struct snd_gain)
#define	SNDIOC_MOVE	_IOW('N', 6, struct snd_move)
#define	SNDIOC_LIST	_IOWR('N', 7, struct snd_list)

/* Byte offsets of the stream page's words (each a uint64_t). Read STREAM_SEQ before and after:
 * an odd value, or a change, means the engine was writing. */
#define	STREAM_SEQ		0
#define	STREAM_MAGIC		8
#define	STREAM_STATE		16	/* 0 stopped, 1 running, 2 orphaned */
#define	STREAM_POSITION		24	/* frames the engine has taken (or put in the ring) */
#define	STREAM_DEVICE_FRAMES	32
#define	STREAM_DEVICE_TIME	40
#define	STREAM_DEADLINE		48
#define	STREAM_PERIOD_FRAMES	56
#define	STREAM_RING_FRAMES	64
#define	STREAM_UNDERRUNS	72
#define	STREAM_OVERRUNS		80
#define	STREAM_UNIT		88	/* the device's unit, ~0 when orphaned */
#define	STREAM_LATENCY		96
#define	STREAM_RATE		104
#define	STREAM_CYCLES		112
#define	STREAM_GAIN		120	/* left percent, right percent << 8 */

#define	STREAM_MAGIC_VALUE	0x3130646e53796241ULL	/* "AbySnd01" */
#define	CLIENT_PAGE		4096
#define	RING_OFFSET		8192

#endif
