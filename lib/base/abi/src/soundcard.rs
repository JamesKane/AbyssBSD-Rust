// SPDX-License-Identifier: BSD-2-Clause
//! `/dev/dsp`, `/dev/mixer` and `/dev/sndstat` requests (`sys/soundcard.h`):
//! the Open Sound System (OSS) 4 interface FreeBSD's `sound(4)` answers.
//!
//! This is FreeBSD 15.1's header: the sample formats (`AFMT_*`), the
//! capability flags, the mixer device indices and masks, every `SNDCTL_DSP_*`
//! and `SOUND_PCM_*` request, the `SNDCTL_SYSINFO` family, and the
//! structures they pass. The legacy sequencer, timer, patch manager and
//! coprocessor requests (`SNDCTL_SEQ_*`, `SNDCTL_TMR_*`, `SNDCTL_FM_*`,
//! `SNDCTL_PMGR_*`, `SNDCTL_COPR_*`, `SNDCTL_MIDI_*`/`MIOSPASSTHRU`, and
//! their structures) are not here: FreeBSD's `sound(4)` has no sequencer.
//!
//! C `long` and `u_long` are 64 bits on every AbyssBSD target, and a user
//! pointer is carried as a `u64`.
//!
//! Behavior reference: sys/sys/soundcard.h, sys/dev/sound/pcm/dsp.c,
//! sys/dev/sound/pcm/mixer.c.

use core::mem::size_of;

use crate::ioctl::{IOC_IN, IOC_OUT, IOC_VOID, ioc_of};
use crate::layout::{Arches, ConstValue};

const IOC_INOUT: u32 = IOC_IN | IOC_OUT;

// Buffer sizes and the `char` array typedefs.

pub const OSS_LONGNAME_SIZE: usize = 64;
pub const OSS_LABEL_SIZE: usize = 16;
pub const OSS_DEVNODE_SIZE: usize = 32;
/// `oss_longname_t`.
pub type OssLongname = [u8; OSS_LONGNAME_SIZE];
/// `oss_label_t`.
pub type OssLabel = [u8; OSS_LABEL_SIZE];
/// `oss_devnode_t`.
pub type OssDevnode = [u8; OSS_DEVNODE_SIZE];
pub const MAX_PEAK_CHANNELS: usize = 128;
/// `oss_peaks_t`: one peak level per channel.
pub type OssPeaks = [u16; MAX_PEAK_CHANNELS];
pub const OSS_ENUM_MAXVALUE: usize = 255;
pub const OSS_MAX_SAMPLE_RATES: usize = 20;
pub const AFMT_QUERY: u32 = 0x00000000;
pub const AFMT_MU_LAW: u32 = 0x00000001;
pub const AFMT_A_LAW: u32 = 0x00000002;
pub const AFMT_IMA_ADPCM: u32 = 0x00000004;
pub const AFMT_U8: u32 = 0x00000008;
pub const AFMT_S16_LE: u32 = 0x00000010;
pub const AFMT_S16_BE: u32 = 0x00000020;
pub const AFMT_S8: u32 = 0x00000040;
pub const AFMT_U16_LE: u32 = 0x00000080;
pub const AFMT_U16_BE: u32 = 0x00000100;
pub const AFMT_MPEG: u32 = 0x00000200;
pub const AFMT_AC3: u32 = 0x00000400;
pub const AFMT_S32_LE: u32 = 0x00001000;
pub const AFMT_S32_BE: u32 = 0x00002000;
pub const AFMT_U32_LE: u32 = 0x00004000;
pub const AFMT_U32_BE: u32 = 0x00008000;
pub const AFMT_S24_LE: u32 = 0x00010000;
pub const AFMT_S24_BE: u32 = 0x00020000;
pub const AFMT_U24_LE: u32 = 0x00040000;
pub const AFMT_U24_BE: u32 = 0x00080000;
pub const AFMT_F32_LE: u32 = 0x10000000;
pub const AFMT_F32_BE: u32 = 0x20000000;
pub const AFMT_S16_NE: u32 = AFMT_S16_LE;
pub const AFMT_S24_NE: u32 = AFMT_S24_LE;
pub const AFMT_S32_NE: u32 = AFMT_S32_LE;
pub const AFMT_U16_NE: u32 = AFMT_U16_LE;
pub const AFMT_U24_NE: u32 = AFMT_U24_LE;
pub const AFMT_U32_NE: u32 = AFMT_U32_LE;
pub const AFMT_S16_OE: u32 = AFMT_S16_BE;
pub const AFMT_S24_OE: u32 = AFMT_S24_BE;
pub const AFMT_S32_OE: u32 = AFMT_S32_BE;
pub const AFMT_U16_OE: u32 = AFMT_U16_BE;
pub const AFMT_U24_OE: u32 = AFMT_U24_BE;
pub const AFMT_U32_OE: u32 = AFMT_U32_BE;
pub const AFMT_F32_NE: u32 = AFMT_F32_LE;
pub const AFMT_F32_OE: u32 = AFMT_F32_BE;
pub const AFMT_FLOAT: u32 = AFMT_F32_NE;
pub const AFMT_STEREO: u32 = 0x10000000;
pub const AFMT_WEIRD: u32 = 0x20000000;
pub const AFMT_FULLDUPLEX: u32 = 0x80000000;
pub const AIOSYNC_PLAY: u32 = 0x1;
pub const AIOSYNC_CAPTURE: u32 = 0x2;
pub const AIOSYNC_SIGNAL: u32 = 0x100;
pub const AIOSYNC_SELECT: u32 = 0x200;
pub const AIOSYNC_READY: u32 = 0x400;
pub const AIOSYNC_FREE: u32 = 0x800;
pub const PCM_CAP_REVISION: u32 = 0x000000ff;
pub const PCM_CAP_DUPLEX: u32 = 0x00000100;
pub const PCM_CAP_REALTIME: u32 = 0x00000200;
pub const PCM_CAP_BATCH: u32 = 0x00000400;
pub const PCM_CAP_COPROC: u32 = 0x00000800;
pub const PCM_CAP_TRIGGER: u32 = 0x00001000;
pub const PCM_CAP_MMAP: u32 = 0x00002000;
pub const PCM_CAP_MULTI: u32 = 0x00004000;
pub const PCM_CAP_BIND: u32 = 0x00008000;
pub const PCM_CAP_INPUT: u32 = 0x00010000;
pub const PCM_CAP_OUTPUT: u32 = 0x00020000;
pub const PCM_CAP_VIRTUAL: u32 = 0x00040000;
pub const PCM_CAP_ANALOGOUT: u32 = 0x00100000;
pub const PCM_CAP_ANALOGIN: u32 = 0x00200000;
pub const PCM_CAP_DIGITALOUT: u32 = 0x00400000;
pub const PCM_CAP_DIGITALIN: u32 = 0x00800000;
pub const PCM_CAP_ADMASK: u32 = 0x00f00000;
pub const PCM_CAP_SPECIAL: u32 = 0x01000000;
pub const PCM_CAP_SHADOW: u32 = 0x00000000;
pub const DSP_CH_MASK: u32 = 0x06000000;
pub const DSP_CH_ANY: u32 = 0x00000000;
pub const DSP_CH_MONO: u32 = 0x02000000;
pub const DSP_CH_STEREO: u32 = 0x04000000;
pub const DSP_CH_MULTI: u32 = 0x06000000;
pub const PCM_CAP_HIDDEN: u32 = 0x08000000;
pub const PCM_CAP_FREERATE: u32 = 0x10000000;
pub const PCM_CAP_MODEM: u32 = 0x20000000;
pub const PCM_CAP_DEFAULT: u32 = 0x40000000;
pub const DSP_CAP_ADMASK: u32 = PCM_CAP_ADMASK;
pub const DSP_CAP_ANALOGIN: u32 = PCM_CAP_ANALOGIN;
pub const DSP_CAP_ANALOGOUT: u32 = PCM_CAP_ANALOGOUT;
pub const DSP_CAP_BATCH: u32 = PCM_CAP_BATCH;
pub const DSP_CAP_BIND: u32 = PCM_CAP_BIND;
pub const DSP_CAP_COPROC: u32 = PCM_CAP_COPROC;
pub const DSP_CAP_DEFAULT: u32 = PCM_CAP_DEFAULT;
pub const DSP_CAP_DIGITALIN: u32 = PCM_CAP_DIGITALIN;
pub const DSP_CAP_DIGITALOUT: u32 = PCM_CAP_DIGITALOUT;
pub const DSP_CAP_DUPLEX: u32 = PCM_CAP_DUPLEX;
pub const DSP_CAP_FREERATE: u32 = PCM_CAP_FREERATE;
pub const DSP_CAP_HIDDEN: u32 = PCM_CAP_HIDDEN;
pub const DSP_CAP_INPUT: u32 = PCM_CAP_INPUT;
pub const DSP_CAP_MMAP: u32 = PCM_CAP_MMAP;
pub const DSP_CAP_MODEM: u32 = PCM_CAP_MODEM;
pub const DSP_CAP_MULTI: u32 = PCM_CAP_MULTI;
pub const DSP_CAP_OUTPUT: u32 = PCM_CAP_OUTPUT;
pub const DSP_CAP_REALTIME: u32 = PCM_CAP_REALTIME;
pub const DSP_CAP_REVISION: u32 = PCM_CAP_REVISION;
pub const DSP_CAP_SHADOW: u32 = PCM_CAP_SHADOW;
pub const DSP_CAP_TRIGGER: u32 = PCM_CAP_TRIGGER;
pub const DSP_CAP_VIRTUAL: u32 = PCM_CAP_VIRTUAL;
pub const PCM_ENABLE_INPUT: u32 = 0x00000001;
pub const PCM_ENABLE_OUTPUT: u32 = 0x00000002;
pub const SOUND_MIXER_NRDEVICES: u32 = 25;
pub const SOUND_MIXER_VOLUME: u32 = 0;
pub const SOUND_MIXER_BASS: u32 = 1;
pub const SOUND_MIXER_TREBLE: u32 = 2;
pub const SOUND_MIXER_SYNTH: u32 = 3;
pub const SOUND_MIXER_PCM: u32 = 4;
pub const SOUND_MIXER_SPEAKER: u32 = 5;
pub const SOUND_MIXER_LINE: u32 = 6;
pub const SOUND_MIXER_MIC: u32 = 7;
pub const SOUND_MIXER_CD: u32 = 8;
pub const SOUND_MIXER_IMIX: u32 = 9;
pub const SOUND_MIXER_ALTPCM: u32 = 10;
pub const SOUND_MIXER_RECLEV: u32 = 11;
pub const SOUND_MIXER_IGAIN: u32 = 12;
pub const SOUND_MIXER_OGAIN: u32 = 13;
pub const SOUND_MIXER_LINE1: u32 = 14;
pub const SOUND_MIXER_LINE2: u32 = 15;
pub const SOUND_MIXER_LINE3: u32 = 16;
pub const SOUND_MIXER_DIGITAL1: u32 = 17;
pub const SOUND_MIXER_DIGITAL2: u32 = 18;
pub const SOUND_MIXER_DIGITAL3: u32 = 19;
pub const SOUND_MIXER_PHONEIN: u32 = 20;
pub const SOUND_MIXER_PHONEOUT: u32 = 21;
pub const SOUND_MIXER_VIDEO: u32 = 22;
pub const SOUND_MIXER_RADIO: u32 = 23;
pub const SOUND_MIXER_MONITOR: u32 = 24;
pub const SOUND_ONOFF_MIN: u32 = 28;
pub const SOUND_ONOFF_MAX: u32 = 30;
pub const SOUND_MIXER_MUTE: u32 = 28;
pub const SOUND_MIXER_ENHANCE: u32 = 29;
pub const SOUND_MIXER_LOUD: u32 = 30;
pub const SOUND_MIXER_NONE: u32 = 31;
pub const SOUND_MIXER_RECSRC: u32 = 0xff;
pub const SOUND_MIXER_DEVMASK: u32 = 0xfe;
pub const SOUND_MIXER_RECMASK: u32 = 0xfd;
pub const SOUND_MIXER_CAPS: u32 = 0xfc;
pub const SOUND_CAP_EXCL_INPUT: u32 = 0x00000001;
pub const SOUND_MIXER_STEREODEVS: u32 = 0xfb;
pub const SOUND_MASK_VOLUME: u32 = 1 << SOUND_MIXER_VOLUME;
pub const SOUND_MASK_BASS: u32 = 1 << SOUND_MIXER_BASS;
pub const SOUND_MASK_TREBLE: u32 = 1 << SOUND_MIXER_TREBLE;
pub const SOUND_MASK_SYNTH: u32 = 1 << SOUND_MIXER_SYNTH;
pub const SOUND_MASK_PCM: u32 = 1 << SOUND_MIXER_PCM;
pub const SOUND_MASK_SPEAKER: u32 = 1 << SOUND_MIXER_SPEAKER;
pub const SOUND_MASK_LINE: u32 = 1 << SOUND_MIXER_LINE;
pub const SOUND_MASK_MIC: u32 = 1 << SOUND_MIXER_MIC;
pub const SOUND_MASK_CD: u32 = 1 << SOUND_MIXER_CD;
pub const SOUND_MASK_IMIX: u32 = 1 << SOUND_MIXER_IMIX;
pub const SOUND_MASK_ALTPCM: u32 = 1 << SOUND_MIXER_ALTPCM;
pub const SOUND_MASK_RECLEV: u32 = 1 << SOUND_MIXER_RECLEV;
pub const SOUND_MASK_IGAIN: u32 = 1 << SOUND_MIXER_IGAIN;
pub const SOUND_MASK_OGAIN: u32 = 1 << SOUND_MIXER_OGAIN;
pub const SOUND_MASK_LINE1: u32 = 1 << SOUND_MIXER_LINE1;
pub const SOUND_MASK_LINE2: u32 = 1 << SOUND_MIXER_LINE2;
pub const SOUND_MASK_LINE3: u32 = 1 << SOUND_MIXER_LINE3;
pub const SOUND_MASK_DIGITAL1: u32 = 1 << SOUND_MIXER_DIGITAL1;
pub const SOUND_MASK_DIGITAL2: u32 = 1 << SOUND_MIXER_DIGITAL2;
pub const SOUND_MASK_DIGITAL3: u32 = 1 << SOUND_MIXER_DIGITAL3;
pub const SOUND_MASK_PHONEIN: u32 = 1 << SOUND_MIXER_PHONEIN;
pub const SOUND_MASK_PHONEOUT: u32 = 1 << SOUND_MIXER_PHONEOUT;
pub const SOUND_MASK_RADIO: u32 = 1 << SOUND_MIXER_RADIO;
pub const SOUND_MASK_VIDEO: u32 = 1 << SOUND_MIXER_VIDEO;
pub const SOUND_MASK_MONITOR: u32 = 1 << SOUND_MIXER_MONITOR;
pub const SOUND_MASK_MUTE: u32 = 1 << SOUND_MIXER_MUTE;
pub const SOUND_MASK_ENHANCE: u32 = 1 << SOUND_MIXER_ENHANCE;
pub const SOUND_MASK_LOUD: u32 = 1 << SOUND_MIXER_LOUD;
pub const LEFT_CHN: u32 = 0;
pub const RIGHT_CHN: u32 = 1;
pub const CHID_UNDEF: u32 = 0;
pub const CHID_L: u32 = 1;
pub const CHID_R: u32 = 2;
pub const CHID_C: u32 = 3;
pub const CHID_LFE: u32 = 4;
pub const CHID_LS: u32 = 5;
pub const CHID_RS: u32 = 6;
pub const CHID_LR: u32 = 7;
pub const CHID_RR: u32 = 8;
pub const CHNORDER_UNDEF: u64 = 0;
pub const CHNORDER_NORMAL: u64 = 0x8765_4321;
pub const DSP_BIND_QUERY: u32 = 0x00000000;
pub const DSP_BIND_FRONT: u32 = 0x00000001;
pub const DSP_BIND_SURR: u32 = 0x00000002;
pub const DSP_BIND_CENTER_LFE: u32 = 0x00000004;
pub const DSP_BIND_HANDSET: u32 = 0x00000008;
pub const DSP_BIND_MIC: u32 = 0x00000010;
pub const DSP_BIND_MODEM1: u32 = 0x00000020;
pub const DSP_BIND_MODEM2: u32 = 0x00000040;
pub const DSP_BIND_I2S: u32 = 0x00000080;
pub const DSP_BIND_SPDIF: u32 = 0x00000100;
pub const DSP_BIND_REAR: u32 = 0x00000200;
pub const MIXT_DEVROOT: u32 = 0;
pub const MIXT_GROUP: u32 = 1;
pub const MIXT_ONOFF: u32 = 2;
pub const MIXT_ENUM: u32 = 3;
pub const MIXT_MONOSLIDER: u32 = 4;
pub const MIXT_STEREOSLIDER: u32 = 5;
pub const MIXT_MESSAGE: u32 = 6;
pub const MIXT_MONOVU: u32 = 7;
pub const MIXT_STEREOVU: u32 = 8;
pub const MIXT_MONOPEAK: u32 = 9;
pub const MIXT_STEREOPEAK: u32 = 10;
pub const MIXT_RADIOGROUP: u32 = 11;
pub const MIXT_MARKER: u32 = 12;
pub const MIXT_VALUE: u32 = 13;
pub const MIXT_HEXVALUE: u32 = 14;
pub const MIXT_MONODB: u32 = 15;
pub const MIXT_STEREODB: u32 = 16;
pub const MIXT_SLIDER: u32 = 17;
pub const MIXT_3D: u32 = 18;
pub const MIXF_READABLE: u32 = 0x00000001;
pub const MIXF_WRITEABLE: u32 = 0x00000002;
pub const MIXF_POLL: u32 = 0x00000004;
pub const MIXF_HZ: u32 = 0x00000008;
pub const MIXF_STRING: u32 = 0x00000010;
pub const MIXF_DYNAMIC: u32 = 0x00000010;
pub const MIXF_OKFAIL: u32 = 0x00000020;
pub const MIXF_FLAT: u32 = 0x00000040;
pub const MIXF_LEGACY: u32 = 0x00000080;
pub const MIXEXT_SCOPE_MASK: u32 = 0x0000003f;
pub const MIXEXT_SCOPE_OTHER: u32 = 0x00000000;
pub const MIXEXT_SCOPE_INPUT: u32 = 0x00000001;
pub const MIXEXT_SCOPE_OUTPUT: u32 = 0x00000002;
pub const MIXEXT_SCOPE_MONITOR: u32 = 0x00000003;
pub const MIXEXT_SCOPE_RECSWITCH: u32 = 0x00000004;
pub const OPEN_READ: u32 = PCM_ENABLE_INPUT;
pub const OPEN_WRITE: u32 = PCM_ENABLE_OUTPUT;
pub const MIXER_CAP_VIRTUAL: u32 = 0x00000001;
pub const MIDI_CAP_MPU401: u32 = 0x00000001;
pub const MIDI_CAP_INPUT: u32 = 0x00000002;
pub const MIDI_CAP_OUTPUT: u32 = 0x00000004;
pub const MIDI_CAP_VIRTUAL: u32 = 0x00000008;
pub const MIDI_CAP_MTCINPUT: u32 = 0x00000010;
pub const MIDI_CAP_CLIENT: u32 = 0x00000020;
pub const MIDI_CAP_SERVER: u32 = 0x00000040;
pub const MIDI_CAP_INTERNAL: u32 = 0x00000080;
pub const MIDI_CAP_EXTERNAL: u32 = 0x00000100;
pub const MIDI_CAP_PTOP: u32 = 0x00000200;
pub const MIDI_CAP_MTC: u32 = 0x00000400;
pub const OPEN_READWRITE: u32 = OPEN_READ | OPEN_WRITE;
pub const MIDI_CAP_INOUT: u32 = MIDI_CAP_INPUT | MIDI_CAP_OUTPUT;

/// `SOUND_DEVICE_LABELS`, indexed by mixer device.
pub const SOUND_DEVICE_LABELS: [&str; SOUND_MIXER_NRDEVICES as usize] = [
    "Vol  ", "Bass ", "Trebl", "Synth", "Pcm  ", "Spkr ", "Line ", "Mic  ", "CD   ", "Mix  ",
    "Pcm2 ", "Rec  ", "IGain", "OGain", "Line1", "Line2", "Line3", "Digital1", "Digital2",
    "Digital3", "PhoneIn", "PhoneOut", "Video", "Radio", "Monitor",
];
/// `SOUND_DEVICE_NAMES`, indexed by mixer device.
pub const SOUND_DEVICE_NAMES: [&str; SOUND_MIXER_NRDEVICES as usize] = [
    "vol", "bass", "treble", "synth", "pcm", "speaker", "line", "mic", "cd", "mix", "pcm2", "rec",
    "igain", "ogain", "line1", "line2", "line3", "dig1", "dig2", "dig3", "phin", "phout", "video",
    "radio", "monitor",
];

/// `MIXER_READ(dev)`: `_IOR('M', dev, int)`.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "`_IOC` keeps the low 8 bits"
)]
pub const fn mixer_read(dev: u32) -> u32 {
    ioc_of(IOC_OUT, b'M', (dev & 0xff) as u8, size_of::<i32>())
}

/// `MIXER_WRITE(dev)`: `_IOWR('M', dev, int)`.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "`_IOC` keeps the low 8 bits"
)]
pub const fn mixer_write(dev: u32) -> u32 {
    ioc_of(IOC_INOUT, b'M', (dev & 0xff) as u8, size_of::<i32>())
}

pub const SOUND_MIXER_READ_VOLUME: u32 = mixer_read(SOUND_MIXER_VOLUME);
pub const SOUND_MIXER_READ_BASS: u32 = mixer_read(SOUND_MIXER_BASS);
pub const SOUND_MIXER_READ_TREBLE: u32 = mixer_read(SOUND_MIXER_TREBLE);
pub const SOUND_MIXER_READ_SYNTH: u32 = mixer_read(SOUND_MIXER_SYNTH);
pub const SOUND_MIXER_READ_PCM: u32 = mixer_read(SOUND_MIXER_PCM);
pub const SOUND_MIXER_READ_SPEAKER: u32 = mixer_read(SOUND_MIXER_SPEAKER);
pub const SOUND_MIXER_READ_LINE: u32 = mixer_read(SOUND_MIXER_LINE);
pub const SOUND_MIXER_READ_MIC: u32 = mixer_read(SOUND_MIXER_MIC);
pub const SOUND_MIXER_READ_CD: u32 = mixer_read(SOUND_MIXER_CD);
pub const SOUND_MIXER_READ_IMIX: u32 = mixer_read(SOUND_MIXER_IMIX);
pub const SOUND_MIXER_READ_ALTPCM: u32 = mixer_read(SOUND_MIXER_ALTPCM);
pub const SOUND_MIXER_READ_RECLEV: u32 = mixer_read(SOUND_MIXER_RECLEV);
pub const SOUND_MIXER_READ_IGAIN: u32 = mixer_read(SOUND_MIXER_IGAIN);
pub const SOUND_MIXER_READ_OGAIN: u32 = mixer_read(SOUND_MIXER_OGAIN);
pub const SOUND_MIXER_READ_LINE1: u32 = mixer_read(SOUND_MIXER_LINE1);
pub const SOUND_MIXER_READ_LINE2: u32 = mixer_read(SOUND_MIXER_LINE2);
pub const SOUND_MIXER_READ_LINE3: u32 = mixer_read(SOUND_MIXER_LINE3);
pub const SOUND_MIXER_READ_DIGITAL1: u32 = mixer_read(SOUND_MIXER_DIGITAL1);
pub const SOUND_MIXER_READ_DIGITAL2: u32 = mixer_read(SOUND_MIXER_DIGITAL2);
pub const SOUND_MIXER_READ_DIGITAL3: u32 = mixer_read(SOUND_MIXER_DIGITAL3);
pub const SOUND_MIXER_READ_PHONEIN: u32 = mixer_read(SOUND_MIXER_PHONEIN);
pub const SOUND_MIXER_READ_PHONEOUT: u32 = mixer_read(SOUND_MIXER_PHONEOUT);
pub const SOUND_MIXER_READ_RADIO: u32 = mixer_read(SOUND_MIXER_RADIO);
pub const SOUND_MIXER_READ_VIDEO: u32 = mixer_read(SOUND_MIXER_VIDEO);
pub const SOUND_MIXER_READ_MONITOR: u32 = mixer_read(SOUND_MIXER_MONITOR);
pub const SOUND_MIXER_READ_MUTE: u32 = mixer_read(SOUND_MIXER_MUTE);
pub const SOUND_MIXER_READ_ENHANCE: u32 = mixer_read(SOUND_MIXER_ENHANCE);
pub const SOUND_MIXER_READ_LOUD: u32 = mixer_read(SOUND_MIXER_LOUD);
pub const SOUND_MIXER_READ_RECSRC: u32 = mixer_read(SOUND_MIXER_RECSRC);
pub const SOUND_MIXER_READ_DEVMASK: u32 = mixer_read(SOUND_MIXER_DEVMASK);
pub const SOUND_MIXER_READ_RECMASK: u32 = mixer_read(SOUND_MIXER_RECMASK);
pub const SOUND_MIXER_READ_STEREODEVS: u32 = mixer_read(SOUND_MIXER_STEREODEVS);
pub const SOUND_MIXER_READ_CAPS: u32 = mixer_read(SOUND_MIXER_CAPS);
pub const SOUND_MIXER_WRITE_VOLUME: u32 = mixer_write(SOUND_MIXER_VOLUME);
pub const SOUND_MIXER_WRITE_BASS: u32 = mixer_write(SOUND_MIXER_BASS);
pub const SOUND_MIXER_WRITE_TREBLE: u32 = mixer_write(SOUND_MIXER_TREBLE);
pub const SOUND_MIXER_WRITE_SYNTH: u32 = mixer_write(SOUND_MIXER_SYNTH);
pub const SOUND_MIXER_WRITE_PCM: u32 = mixer_write(SOUND_MIXER_PCM);
pub const SOUND_MIXER_WRITE_SPEAKER: u32 = mixer_write(SOUND_MIXER_SPEAKER);
pub const SOUND_MIXER_WRITE_LINE: u32 = mixer_write(SOUND_MIXER_LINE);
pub const SOUND_MIXER_WRITE_MIC: u32 = mixer_write(SOUND_MIXER_MIC);
pub const SOUND_MIXER_WRITE_CD: u32 = mixer_write(SOUND_MIXER_CD);
pub const SOUND_MIXER_WRITE_IMIX: u32 = mixer_write(SOUND_MIXER_IMIX);
pub const SOUND_MIXER_WRITE_ALTPCM: u32 = mixer_write(SOUND_MIXER_ALTPCM);
pub const SOUND_MIXER_WRITE_RECLEV: u32 = mixer_write(SOUND_MIXER_RECLEV);
pub const SOUND_MIXER_WRITE_IGAIN: u32 = mixer_write(SOUND_MIXER_IGAIN);
pub const SOUND_MIXER_WRITE_OGAIN: u32 = mixer_write(SOUND_MIXER_OGAIN);
pub const SOUND_MIXER_WRITE_LINE1: u32 = mixer_write(SOUND_MIXER_LINE1);
pub const SOUND_MIXER_WRITE_LINE2: u32 = mixer_write(SOUND_MIXER_LINE2);
pub const SOUND_MIXER_WRITE_LINE3: u32 = mixer_write(SOUND_MIXER_LINE3);
pub const SOUND_MIXER_WRITE_DIGITAL1: u32 = mixer_write(SOUND_MIXER_DIGITAL1);
pub const SOUND_MIXER_WRITE_DIGITAL2: u32 = mixer_write(SOUND_MIXER_DIGITAL2);
pub const SOUND_MIXER_WRITE_DIGITAL3: u32 = mixer_write(SOUND_MIXER_DIGITAL3);
pub const SOUND_MIXER_WRITE_PHONEIN: u32 = mixer_write(SOUND_MIXER_PHONEIN);
pub const SOUND_MIXER_WRITE_PHONEOUT: u32 = mixer_write(SOUND_MIXER_PHONEOUT);
pub const SOUND_MIXER_WRITE_RADIO: u32 = mixer_write(SOUND_MIXER_RADIO);
pub const SOUND_MIXER_WRITE_VIDEO: u32 = mixer_write(SOUND_MIXER_VIDEO);
pub const SOUND_MIXER_WRITE_MONITOR: u32 = mixer_write(SOUND_MIXER_MONITOR);
pub const SOUND_MIXER_WRITE_MUTE: u32 = mixer_write(SOUND_MIXER_MUTE);
pub const SOUND_MIXER_WRITE_ENHANCE: u32 = mixer_write(SOUND_MIXER_ENHANCE);
pub const SOUND_MIXER_WRITE_LOUD: u32 = mixer_write(SOUND_MIXER_LOUD);
pub const SOUND_MIXER_WRITE_RECSRC: u32 = mixer_write(SOUND_MIXER_RECSRC);

/// `struct snd_size`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SndSize {
    pub play_size: i32,
    pub rec_size: i32,
}

impl SndSize {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            play_size: 0,
            rec_size: 0,
        }
    }
}

/// `snd_chan_param`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SndChanParam {
    pub play_rate: u64,
    pub rec_rate: u64,
    pub play_format: u64,
    pub rec_format: u64,
}

impl SndChanParam {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            play_rate: 0,
            rec_rate: 0,
            play_format: 0,
            rec_format: 0,
        }
    }
}

/// `snd_mix_param`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SndMixParam {
    pub subdev: u8,
    pub line: u8,
    pub left: u8,
    pub right: u8,
}

impl SndMixParam {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            subdev: 0,
            line: 0,
            left: 0,
            right: 0,
        }
    }
}

/// `snd_sync_parm`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SndSyncParm {
    pub chan: i64,
    pub pos: i64,
}

impl SndSyncParm {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self { chan: 0, pos: 0 }
    }
}

/// `snd_capabilities`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SndCapabilities {
    pub rate_min: u64,
    pub rate_max: u64,
    pub formats: u64,
    pub bufsize: u64,
    pub mixers: u64,
    pub inputs: u64,
    pub left: u16,
    pub right: u16,
}

impl SndCapabilities {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            rate_min: 0,
            rate_max: 0,
            formats: 0,
            bufsize: 0,
            mixers: 0,
            inputs: 0,
            left: 0,
            right: 0,
        }
    }
}

/// `audio_buf_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioBufInfo {
    pub fragments: i32,
    pub fragstotal: i32,
    pub fragsize: i32,
    pub bytes: i32,
}

impl AudioBufInfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            fragments: 0,
            fragstotal: 0,
            fragsize: 0,
            bytes: 0,
        }
    }
}

/// `count_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountInfo {
    pub bytes: i32,
    pub blocks: i32,
    pub ptr: i32,
}

impl CountInfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            bytes: 0,
            blocks: 0,
            ptr: 0,
        }
    }
}

/// `buffmem_desc`.
///
/// `caddr_t buffer` is a user address.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuffmemDesc {
    pub buffer: u64,
    pub size: i32,
}

impl BuffmemDesc {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self { buffer: 0, size: 0 }
    }
}

/// `audio_errinfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioErrinfo {
    pub play_underruns: i32,
    pub rec_overruns: i32,
    pub play_ptradjust: u32,
    pub rec_ptradjust: u32,
    pub play_errorcount: i32,
    pub rec_errorcount: i32,
    pub play_lasterror: i32,
    pub rec_lasterror: i32,
    pub play_errorparm: i64,
    pub rec_errorparm: i64,
    pub filler: [i32; 16],
}

impl AudioErrinfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            play_underruns: 0,
            rec_overruns: 0,
            play_ptradjust: 0,
            rec_ptradjust: 0,
            play_errorcount: 0,
            rec_errorcount: 0,
            play_lasterror: 0,
            rec_lasterror: 0,
            play_errorparm: 0,
            rec_errorparm: 0,
            filler: [0; 16],
        }
    }
}

/// `oss_syncgroup`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssSyncgroup {
    pub id: i32,
    pub mode: i32,
    pub filler: [i32; 16],
}

impl OssSyncgroup {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            id: 0,
            mode: 0,
            filler: [0; 16],
        }
    }
}

/// `oss_count_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssCount {
    pub samples: i64,
    pub fifo_samples: i32,
    pub filler: [i32; 32],
}

impl OssCount {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            samples: 0,
            fifo_samples: 0,
            filler: [0; 32],
        }
    }
}

/// `mixer_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MixerInfo {
    pub id: [u8; 16],
    pub name: [u8; 32],
    pub modify_counter: i32,
    pub fillers: [i32; 10],
}

impl MixerInfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            id: [0; 16],
            name: [0; 32],
            modify_counter: 0,
            fillers: [0; 10],
        }
    }
}

/// `oss_sysinfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssSysinfo {
    pub product: [u8; 32],
    pub version: [u8; 32],
    pub versionnum: i32,
    pub options: [u8; 128],
    pub numaudios: i32,
    pub openedaudio: [i32; 8],
    pub numsynths: i32,
    pub nummidis: i32,
    pub numtimers: i32,
    pub nummixers: i32,
    pub openedmidi: [i32; 8],
    pub numcards: i32,
    pub numaudioengines: i32,
    pub license: [u8; 16],
    pub revision_info: [u8; 256],
    pub filler: [i32; 172],
}

impl OssSysinfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            product: [0; 32],
            version: [0; 32],
            versionnum: 0,
            options: [0; 128],
            numaudios: 0,
            openedaudio: [0; 8],
            numsynths: 0,
            nummidis: 0,
            numtimers: 0,
            nummixers: 0,
            openedmidi: [0; 8],
            numcards: 0,
            numaudioengines: 0,
            license: [0; 16],
            revision_info: [0; 256],
            filler: [0; 172],
        }
    }
}

/// `oss_mixext`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssMixext {
    pub dev: i32,
    pub ctrl: i32,
    pub r#type: i32,
    pub maxvalue: i32,
    pub minvalue: i32,
    pub flags: i32,
    pub id: [u8; 16],
    pub parent: i32,
    pub dummy: i32,
    pub timestamp: i32,
    pub data: [u8; 64],
    pub enum_present: [u8; 32],
    pub control_no: i32,
    pub desc: u32,
    pub extname: [u8; 32],
    pub update_counter: i32,
    pub filler: [i32; 7],
}

impl OssMixext {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dev: 0,
            ctrl: 0,
            r#type: 0,
            maxvalue: 0,
            minvalue: 0,
            flags: 0,
            id: [0; 16],
            parent: 0,
            dummy: 0,
            timestamp: 0,
            data: [0; 64],
            enum_present: [0; 32],
            control_no: 0,
            desc: 0,
            extname: [0; 32],
            update_counter: 0,
            filler: [0; 7],
        }
    }
}

/// `oss_mixext_root`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssMixextRoot {
    pub id: [u8; 16],
    pub name: [u8; 48],
}

impl OssMixextRoot {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            id: [0; 16],
            name: [0; 48],
        }
    }
}

/// `oss_mixer_value`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssMixerValue {
    pub dev: i32,
    pub ctrl: i32,
    pub value: i32,
    pub flags: i32,
    pub timestamp: i32,
    pub filler: [i32; 8],
}

impl OssMixerValue {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dev: 0,
            ctrl: 0,
            value: 0,
            flags: 0,
            timestamp: 0,
            filler: [0; 8],
        }
    }
}

/// `oss_mixer_enuminfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssMixerEnuminfo {
    pub dev: i32,
    pub ctrl: i32,
    pub nvalues: i32,
    pub version: i32,
    pub strindex: [i16; 255],
    pub strings: [u8; 3000],
}

impl OssMixerEnuminfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dev: 0,
            ctrl: 0,
            nvalues: 0,
            version: 0,
            strindex: [0; 255],
            strings: [0; 3000],
        }
    }
}

/// `oss_audioinfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssAudioinfo {
    pub dev: i32,
    pub name: [u8; 64],
    pub busy: i32,
    pub pid: i32,
    pub caps: i32,
    pub iformats: i32,
    pub oformats: i32,
    pub magic: i32,
    pub cmd: [u8; 64],
    pub card_number: i32,
    pub port_number: i32,
    pub mixer_dev: i32,
    pub legacy_device: i32,
    pub enabled: i32,
    pub flags: i32,
    pub min_rate: i32,
    pub max_rate: i32,
    pub min_channels: i32,
    pub max_channels: i32,
    pub binding: i32,
    pub rate_source: i32,
    pub handle: [u8; 32],
    pub nrates: u32,
    pub rates: [u32; 20],
    pub song_name: OssLongname,
    pub label: OssLabel,
    pub latency: i32,
    pub devnode: OssDevnode,
    pub next_play_engine: i32,
    pub next_rec_engine: i32,
    pub filler: [i32; 184],
}

impl OssAudioinfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dev: 0,
            name: [0; 64],
            busy: 0,
            pid: 0,
            caps: 0,
            iformats: 0,
            oformats: 0,
            magic: 0,
            cmd: [0; 64],
            card_number: 0,
            port_number: 0,
            mixer_dev: 0,
            legacy_device: 0,
            enabled: 0,
            flags: 0,
            min_rate: 0,
            max_rate: 0,
            min_channels: 0,
            max_channels: 0,
            binding: 0,
            rate_source: 0,
            handle: [0; 32],
            nrates: 0,
            rates: [0; 20],
            song_name: [0; OSS_LONGNAME_SIZE],
            label: [0; OSS_LABEL_SIZE],
            latency: 0,
            devnode: [0; OSS_DEVNODE_SIZE],
            next_play_engine: 0,
            next_rec_engine: 0,
            filler: [0; 184],
        }
    }
}

/// `oss_mixerinfo`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssMixerinfo {
    pub dev: i32,
    pub id: [u8; 16],
    pub name: [u8; 32],
    pub modify_counter: i32,
    pub card_number: i32,
    pub port_number: i32,
    pub handle: [u8; 32],
    pub magic: i32,
    pub enabled: i32,
    pub caps: i32,
    pub flags: i32,
    pub nrext: i32,
    pub priority: i32,
    pub devnode: OssDevnode,
    pub legacy_device: i32,
    pub filler: [i32; 245],
}

impl OssMixerinfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dev: 0,
            id: [0; 16],
            name: [0; 32],
            modify_counter: 0,
            card_number: 0,
            port_number: 0,
            handle: [0; 32],
            magic: 0,
            enabled: 0,
            caps: 0,
            flags: 0,
            nrext: 0,
            priority: 0,
            devnode: [0; OSS_DEVNODE_SIZE],
            legacy_device: 0,
            filler: [0; 245],
        }
    }
}

/// `oss_midi_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssMidiInfo {
    pub dev: i32,
    pub name: [u8; 64],
    pub busy: i32,
    pub pid: i32,
    pub cmd: [u8; 64],
    pub caps: i32,
    pub magic: i32,
    pub card_number: i32,
    pub port_number: i32,
    pub enabled: i32,
    pub flags: i32,
    pub handle: [u8; 32],
    pub song_name: OssLongname,
    pub label: OssLabel,
    pub latency: i32,
    pub filler: [i32; 244],
}

impl OssMidiInfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dev: 0,
            name: [0; 64],
            busy: 0,
            pid: 0,
            cmd: [0; 64],
            caps: 0,
            magic: 0,
            card_number: 0,
            port_number: 0,
            enabled: 0,
            flags: 0,
            handle: [0; 32],
            song_name: [0; OSS_LONGNAME_SIZE],
            label: [0; OSS_LABEL_SIZE],
            latency: 0,
            filler: [0; 244],
        }
    }
}

/// `oss_card_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OssCardInfo {
    pub card: i32,
    pub shortname: [u8; 16],
    pub longname: [u8; 128],
    pub flags: i32,
    pub hw_info: [u8; 400],
    pub intr_count: i32,
    pub ack_count: i32,
    pub filler: [i32; 154],
}

impl OssCardInfo {
    /// All zero.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            card: 0,
            shortname: [0; 16],
            longname: [0; 128],
            flags: 0,
            hw_info: [0; 400],
            intr_count: 0,
            ack_count: 0,
            filler: [0; 154],
        }
    }
}

pub const AIONWRITE: u32 = ioc_of(IOC_OUT, b'A', 10, size_of::<i32>());
pub const AIOGSIZE: u32 = ioc_of(IOC_OUT, b'A', 11, size_of::<SndSize>());
pub const AIOSSIZE: u32 = ioc_of(IOC_INOUT, b'A', 11, size_of::<SndSize>());
pub const AIOGFMT: u32 = ioc_of(IOC_OUT, b'f', 12, size_of::<SndChanParam>());
pub const AIOSFMT: u32 = ioc_of(IOC_INOUT, b'f', 12, size_of::<SndChanParam>());
pub const AIOGMIX: u32 = ioc_of(IOC_INOUT, b'A', 13, size_of::<SndMixParam>());
pub const AIOSMIX: u32 = ioc_of(IOC_INOUT, b'A', 14, size_of::<SndMixParam>());
pub const AIOSTOP: u32 = ioc_of(IOC_INOUT, b'A', 15, size_of::<i32>());
pub const AIOSYNC: u32 = ioc_of(IOC_INOUT, b'A', 15, size_of::<SndSyncParm>());
pub const AIOGCAP: u32 = ioc_of(IOC_INOUT, b'A', 15, size_of::<SndCapabilities>());
pub const SNDCTL_DSP_HALT: u32 = ioc_of(IOC_VOID, b'P', 0, 0);
pub const SNDCTL_DSP_RESET: u32 = SNDCTL_DSP_HALT;
pub const SNDCTL_DSP_SYNC: u32 = ioc_of(IOC_VOID, b'P', 1, 0);
pub const SNDCTL_DSP_SPEED: u32 = ioc_of(IOC_INOUT, b'P', 2, size_of::<i32>());
pub const SNDCTL_DSP_STEREO: u32 = ioc_of(IOC_INOUT, b'P', 3, size_of::<i32>());
pub const SNDCTL_DSP_GETBLKSIZE: u32 = ioc_of(IOC_OUT, b'P', 4, size_of::<i32>());
pub const SNDCTL_DSP_SETBLKSIZE: u32 = ioc_of(IOC_IN, b'P', 4, size_of::<i32>());
pub const SNDCTL_DSP_SETFMT: u32 = ioc_of(IOC_INOUT, b'P', 5, size_of::<i32>());
pub const SOUND_PCM_WRITE_CHANNELS: u32 = ioc_of(IOC_INOUT, b'P', 6, size_of::<i32>());
pub const SNDCTL_DSP_CHANNELS: u32 = SOUND_PCM_WRITE_CHANNELS;
pub const SOUND_PCM_WRITE_FILTER: u32 = ioc_of(IOC_INOUT, b'P', 7, size_of::<i32>());
pub const SNDCTL_DSP_POST: u32 = ioc_of(IOC_VOID, b'P', 8, 0);
pub const SNDCTL_DSP_SUBDIVIDE: u32 = ioc_of(IOC_INOUT, b'P', 9, size_of::<i32>());
pub const SNDCTL_DSP_SETFRAGMENT: u32 = ioc_of(IOC_INOUT, b'P', 10, size_of::<i32>());
pub const SNDCTL_DSP_GETFMTS: u32 = ioc_of(IOC_OUT, b'P', 11, size_of::<i32>());
pub const SNDCTL_DSP_GETOSPACE: u32 = ioc_of(IOC_OUT, b'P', 12, size_of::<AudioBufInfo>());
pub const SNDCTL_DSP_GETISPACE: u32 = ioc_of(IOC_OUT, b'P', 13, size_of::<AudioBufInfo>());
pub const SNDCTL_DSP_NONBLOCK: u32 = ioc_of(IOC_VOID, b'P', 14, 0);
pub const SNDCTL_DSP_GETCAPS: u32 = ioc_of(IOC_OUT, b'P', 15, size_of::<i32>());
pub const SNDCTL_DSP_GETTRIGGER: u32 = ioc_of(IOC_OUT, b'P', 16, size_of::<i32>());
pub const SNDCTL_DSP_SETTRIGGER: u32 = ioc_of(IOC_IN, b'P', 16, size_of::<i32>());
pub const SNDCTL_DSP_GETIPTR: u32 = ioc_of(IOC_OUT, b'P', 17, size_of::<CountInfo>());
pub const SNDCTL_DSP_GETOPTR: u32 = ioc_of(IOC_OUT, b'P', 18, size_of::<CountInfo>());
pub const SNDCTL_DSP_MAPINBUF: u32 = ioc_of(IOC_OUT, b'P', 19, size_of::<BuffmemDesc>());
pub const SNDCTL_DSP_MAPOUTBUF: u32 = ioc_of(IOC_OUT, b'P', 20, size_of::<BuffmemDesc>());
pub const SNDCTL_DSP_SETSYNCRO: u32 = ioc_of(IOC_VOID, b'P', 21, 0);
pub const SNDCTL_DSP_SETDUPLEX: u32 = ioc_of(IOC_VOID, b'P', 22, 0);
pub const SNDCTL_DSP_GETODELAY: u32 = ioc_of(IOC_OUT, b'P', 23, size_of::<i32>());
pub const SOUND_PCM_READ_RATE: u32 = ioc_of(IOC_OUT, b'P', 2, size_of::<i32>());
pub const SOUND_PCM_READ_CHANNELS: u32 = ioc_of(IOC_OUT, b'P', 6, size_of::<i32>());
pub const SOUND_PCM_READ_BITS: u32 = ioc_of(IOC_OUT, b'P', 5, size_of::<i32>());
pub const SOUND_PCM_READ_FILTER: u32 = ioc_of(IOC_OUT, b'P', 7, size_of::<i32>());
pub const SOUND_MIXER_INFO: u32 = ioc_of(IOC_OUT, b'M', 101, size_of::<MixerInfo>());
pub const SNDCTL_DSP_SAMPLESIZE: u32 = SNDCTL_DSP_SETFMT;
pub const SOUND_PCM_WRITE_BITS: u32 = SNDCTL_DSP_SETFMT;
pub const SOUND_PCM_SETFMT: u32 = SNDCTL_DSP_SETFMT;
pub const SOUND_PCM_WRITE_RATE: u32 = SNDCTL_DSP_SPEED;
pub const SOUND_PCM_POST: u32 = SNDCTL_DSP_POST;
pub const SOUND_PCM_RESET: u32 = SNDCTL_DSP_RESET;
pub const SOUND_PCM_SYNC: u32 = SNDCTL_DSP_SYNC;
pub const SOUND_PCM_SUBDIVIDE: u32 = SNDCTL_DSP_SUBDIVIDE;
pub const SOUND_PCM_SETFRAGMENT: u32 = SNDCTL_DSP_SETFRAGMENT;
pub const SOUND_PCM_GETFMTS: u32 = SNDCTL_DSP_GETFMTS;
pub const SOUND_PCM_GETOSPACE: u32 = SNDCTL_DSP_GETOSPACE;
pub const SOUND_PCM_GETISPACE: u32 = SNDCTL_DSP_GETISPACE;
pub const SOUND_PCM_NONBLOCK: u32 = SNDCTL_DSP_NONBLOCK;
pub const SOUND_PCM_GETCAPS: u32 = SNDCTL_DSP_GETCAPS;
pub const SOUND_PCM_GETTRIGGER: u32 = SNDCTL_DSP_GETTRIGGER;
pub const SOUND_PCM_SETTRIGGER: u32 = SNDCTL_DSP_SETTRIGGER;
pub const SOUND_PCM_SETSYNCRO: u32 = SNDCTL_DSP_SETSYNCRO;
pub const SOUND_PCM_GETIPTR: u32 = SNDCTL_DSP_GETIPTR;
pub const SOUND_PCM_GETOPTR: u32 = SNDCTL_DSP_GETOPTR;
pub const SOUND_PCM_MAPINBUF: u32 = SNDCTL_DSP_MAPINBUF;
pub const SOUND_PCM_MAPOUTBUF: u32 = SNDCTL_DSP_MAPOUTBUF;
pub const SNDCTL_DSP_GETPLAYVOL: u32 = ioc_of(IOC_OUT, b'P', 24, size_of::<i32>());
pub const SNDCTL_DSP_SETPLAYVOL: u32 = ioc_of(IOC_INOUT, b'P', 24, size_of::<i32>());
pub const SNDCTL_DSP_GETERROR: u32 = ioc_of(IOC_OUT, b'P', 25, size_of::<AudioErrinfo>());
pub const SNDCTL_DSP_SYNCGROUP: u32 = ioc_of(IOC_INOUT, b'P', 28, size_of::<OssSyncgroup>());
pub const SNDCTL_DSP_SYNCSTART: u32 = ioc_of(IOC_IN, b'P', 29, size_of::<i32>());
pub const SNDCTL_DSP_COOKEDMODE: u32 = ioc_of(IOC_IN, b'P', 30, size_of::<i32>());
pub const SNDCTL_DSP_SILENCE: u32 = ioc_of(IOC_VOID, b'P', 31, 0);
pub const SNDCTL_DSP_SKIP: u32 = ioc_of(IOC_VOID, b'P', 32, 0);
pub const SNDCTL_DSP_HALT_INPUT: u32 = ioc_of(IOC_VOID, b'P', 33, 0);
pub const SNDCTL_DSP_RESET_INPUT: u32 = SNDCTL_DSP_HALT_INPUT;
pub const SNDCTL_DSP_HALT_OUTPUT: u32 = ioc_of(IOC_VOID, b'P', 34, 0);
pub const SNDCTL_DSP_RESET_OUTPUT: u32 = SNDCTL_DSP_HALT_OUTPUT;
pub const SNDCTL_DSP_LOW_WATER: u32 = ioc_of(IOC_IN, b'P', 34, size_of::<i32>());
pub const SNDCTL_DSP_CURRENT_IPTR: u32 = ioc_of(IOC_OUT, b'P', 35, size_of::<OssCount>());
pub const SNDCTL_DSP_CURRENT_OPTR: u32 = ioc_of(IOC_OUT, b'P', 36, size_of::<OssCount>());
pub const SNDCTL_DSP_GET_RECSRC_NAMES: u32 =
    ioc_of(IOC_OUT, b'P', 37, size_of::<OssMixerEnuminfo>());
pub const SNDCTL_DSP_GET_RECSRC: u32 = ioc_of(IOC_OUT, b'P', 38, size_of::<i32>());
pub const SNDCTL_DSP_SET_RECSRC: u32 = ioc_of(IOC_INOUT, b'P', 38, size_of::<i32>());
pub const SNDCTL_DSP_GET_PLAYTGT_NAMES: u32 =
    ioc_of(IOC_OUT, b'P', 39, size_of::<OssMixerEnuminfo>());
pub const SNDCTL_DSP_GET_PLAYTGT: u32 = ioc_of(IOC_OUT, b'P', 40, size_of::<i32>());
pub const SNDCTL_DSP_SET_PLAYTGT: u32 = ioc_of(IOC_INOUT, b'P', 40, size_of::<i32>());
pub const SNDCTL_DSP_GETRECVOL: u32 = ioc_of(IOC_OUT, b'P', 41, size_of::<i32>());
pub const SNDCTL_DSP_SETRECVOL: u32 = ioc_of(IOC_INOUT, b'P', 41, size_of::<i32>());
pub const SNDCTL_DSP_GET_CHNORDER: u32 = ioc_of(IOC_OUT, b'P', 42, size_of::<u64>());
pub const SNDCTL_DSP_SET_CHNORDER: u32 = ioc_of(IOC_INOUT, b'P', 42, size_of::<u64>());
pub const SNDCTL_DSP_GETIPEAKS: u32 = ioc_of(IOC_OUT, b'P', 43, size_of::<OssPeaks>());
pub const SNDCTL_DSP_GETOPEAKS: u32 = ioc_of(IOC_OUT, b'P', 44, size_of::<OssPeaks>());
pub const SNDCTL_DSP_POLICY: u32 = ioc_of(IOC_IN, b'P', 45, size_of::<i32>());
pub const SNDCTL_DSP_GETCHANNELMASK: u32 = ioc_of(IOC_INOUT, b'P', 64, size_of::<i32>());
pub const SNDCTL_DSP_BIND_CHANNEL: u32 = ioc_of(IOC_INOUT, b'P', 65, size_of::<i32>());
pub const OSS_GETVERSION: u32 = ioc_of(IOC_OUT, b'M', 118, size_of::<i32>());
pub const SNDCTL_SYSINFO: u32 = ioc_of(IOC_OUT, b'X', 1, size_of::<OssSysinfo>());
pub const OSS_SYSINFO: u32 = SNDCTL_SYSINFO;
pub const SNDCTL_MIX_NRMIX: u32 = ioc_of(IOC_OUT, b'X', 2, size_of::<i32>());
pub const SNDCTL_MIX_NREXT: u32 = ioc_of(IOC_INOUT, b'X', 3, size_of::<i32>());
pub const SNDCTL_MIX_EXTINFO: u32 = ioc_of(IOC_INOUT, b'X', 4, size_of::<OssMixext>());
pub const SNDCTL_MIX_READ: u32 = ioc_of(IOC_INOUT, b'X', 5, size_of::<OssMixerValue>());
pub const SNDCTL_MIX_WRITE: u32 = ioc_of(IOC_INOUT, b'X', 6, size_of::<OssMixerValue>());
pub const SNDCTL_AUDIOINFO: u32 = ioc_of(IOC_INOUT, b'X', 7, size_of::<OssAudioinfo>());
pub const SNDCTL_MIX_ENUMINFO: u32 = ioc_of(IOC_INOUT, b'X', 8, size_of::<OssMixerEnuminfo>());
pub const SNDCTL_MIDIINFO: u32 = ioc_of(IOC_INOUT, b'X', 9, size_of::<OssMidiInfo>());
pub const SNDCTL_MIXERINFO: u32 = ioc_of(IOC_INOUT, b'X', 10, size_of::<OssMixerinfo>());
pub const SNDCTL_CARDINFO: u32 = ioc_of(IOC_INOUT, b'X', 11, size_of::<OssCardInfo>());
pub const SNDCTL_ENGINEINFO: u32 = ioc_of(IOC_INOUT, b'X', 12, size_of::<OssAudioinfo>());
pub const SNDCTL_AUDIOINFO_EX: u32 = ioc_of(IOC_INOUT, b'X', 13, size_of::<OssAudioinfo>());
pub const SNDCTL_SETSONG: u32 = ioc_of(IOC_IN, b'Y', 2, size_of::<OssLongname>());
pub const SNDCTL_GETSONG: u32 = ioc_of(IOC_OUT, b'Y', 2, size_of::<OssLongname>());
pub const SNDCTL_SETNAME: u32 = ioc_of(IOC_IN, b'Y', 3, size_of::<OssLongname>());
pub const SNDCTL_SETLABEL: u32 = ioc_of(IOC_IN, b'Y', 4, size_of::<OssLabel>());
pub const SNDCTL_GETLABEL: u32 = ioc_of(IOC_OUT, b'Y', 4, size_of::<OssLabel>());

const fn c(c_name: &'static str, value: i64) -> ConstValue {
    ConstValue {
        c_name,
        header: "sys/soundcard.h",
        value,
        arches: Arches::All,
    }
}

#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    reason = "every value fits an i64"
)]
pub(crate) const CONSTANTS: &[ConstValue] = &[
    c("OSS_LONGNAME_SIZE", OSS_LONGNAME_SIZE as i64),
    c("OSS_LABEL_SIZE", OSS_LABEL_SIZE as i64),
    c("OSS_DEVNODE_SIZE", OSS_DEVNODE_SIZE as i64),
    c("MAX_PEAK_CHANNELS", MAX_PEAK_CHANNELS as i64),
    c("OSS_ENUM_MAXVALUE", OSS_ENUM_MAXVALUE as i64),
    c("OSS_MAX_SAMPLE_RATES", OSS_MAX_SAMPLE_RATES as i64),
    c("AFMT_QUERY", AFMT_QUERY as i64),
    c("AFMT_MU_LAW", AFMT_MU_LAW as i64),
    c("AFMT_A_LAW", AFMT_A_LAW as i64),
    c("AFMT_IMA_ADPCM", AFMT_IMA_ADPCM as i64),
    c("AFMT_U8", AFMT_U8 as i64),
    c("AFMT_S16_LE", AFMT_S16_LE as i64),
    c("AFMT_S16_BE", AFMT_S16_BE as i64),
    c("AFMT_S8", AFMT_S8 as i64),
    c("AFMT_U16_LE", AFMT_U16_LE as i64),
    c("AFMT_U16_BE", AFMT_U16_BE as i64),
    c("AFMT_MPEG", AFMT_MPEG as i64),
    c("AFMT_AC3", AFMT_AC3 as i64),
    c("AFMT_S32_LE", AFMT_S32_LE as i64),
    c("AFMT_S32_BE", AFMT_S32_BE as i64),
    c("AFMT_U32_LE", AFMT_U32_LE as i64),
    c("AFMT_U32_BE", AFMT_U32_BE as i64),
    c("AFMT_S24_LE", AFMT_S24_LE as i64),
    c("AFMT_S24_BE", AFMT_S24_BE as i64),
    c("AFMT_U24_LE", AFMT_U24_LE as i64),
    c("AFMT_U24_BE", AFMT_U24_BE as i64),
    c("AFMT_F32_LE", AFMT_F32_LE as i64),
    c("AFMT_F32_BE", AFMT_F32_BE as i64),
    c("AFMT_S16_NE", AFMT_S16_NE as i64),
    c("AFMT_S24_NE", AFMT_S24_NE as i64),
    c("AFMT_S32_NE", AFMT_S32_NE as i64),
    c("AFMT_U16_NE", AFMT_U16_NE as i64),
    c("AFMT_U24_NE", AFMT_U24_NE as i64),
    c("AFMT_U32_NE", AFMT_U32_NE as i64),
    c("AFMT_S16_OE", AFMT_S16_OE as i64),
    c("AFMT_S24_OE", AFMT_S24_OE as i64),
    c("AFMT_S32_OE", AFMT_S32_OE as i64),
    c("AFMT_U16_OE", AFMT_U16_OE as i64),
    c("AFMT_U24_OE", AFMT_U24_OE as i64),
    c("AFMT_U32_OE", AFMT_U32_OE as i64),
    c("AFMT_F32_NE", AFMT_F32_NE as i64),
    c("AFMT_F32_OE", AFMT_F32_OE as i64),
    c("AFMT_FLOAT", AFMT_FLOAT as i64),
    c("AFMT_STEREO", AFMT_STEREO as i64),
    c("AFMT_WEIRD", AFMT_WEIRD as i64),
    c("AFMT_FULLDUPLEX", AFMT_FULLDUPLEX as i64),
    c("AIOSYNC_PLAY", AIOSYNC_PLAY as i64),
    c("AIOSYNC_CAPTURE", AIOSYNC_CAPTURE as i64),
    c("AIOSYNC_SIGNAL", AIOSYNC_SIGNAL as i64),
    c("AIOSYNC_SELECT", AIOSYNC_SELECT as i64),
    c("AIOSYNC_READY", AIOSYNC_READY as i64),
    c("AIOSYNC_FREE", AIOSYNC_FREE as i64),
    c("PCM_CAP_REVISION", PCM_CAP_REVISION as i64),
    c("PCM_CAP_DUPLEX", PCM_CAP_DUPLEX as i64),
    c("PCM_CAP_REALTIME", PCM_CAP_REALTIME as i64),
    c("PCM_CAP_BATCH", PCM_CAP_BATCH as i64),
    c("PCM_CAP_COPROC", PCM_CAP_COPROC as i64),
    c("PCM_CAP_TRIGGER", PCM_CAP_TRIGGER as i64),
    c("PCM_CAP_MMAP", PCM_CAP_MMAP as i64),
    c("PCM_CAP_MULTI", PCM_CAP_MULTI as i64),
    c("PCM_CAP_BIND", PCM_CAP_BIND as i64),
    c("PCM_CAP_INPUT", PCM_CAP_INPUT as i64),
    c("PCM_CAP_OUTPUT", PCM_CAP_OUTPUT as i64),
    c("PCM_CAP_VIRTUAL", PCM_CAP_VIRTUAL as i64),
    c("PCM_CAP_ANALOGOUT", PCM_CAP_ANALOGOUT as i64),
    c("PCM_CAP_ANALOGIN", PCM_CAP_ANALOGIN as i64),
    c("PCM_CAP_DIGITALOUT", PCM_CAP_DIGITALOUT as i64),
    c("PCM_CAP_DIGITALIN", PCM_CAP_DIGITALIN as i64),
    c("PCM_CAP_ADMASK", PCM_CAP_ADMASK as i64),
    c("PCM_CAP_SPECIAL", PCM_CAP_SPECIAL as i64),
    c("PCM_CAP_SHADOW", PCM_CAP_SHADOW as i64),
    c("DSP_CH_MASK", DSP_CH_MASK as i64),
    c("DSP_CH_ANY", DSP_CH_ANY as i64),
    c("DSP_CH_MONO", DSP_CH_MONO as i64),
    c("DSP_CH_STEREO", DSP_CH_STEREO as i64),
    c("DSP_CH_MULTI", DSP_CH_MULTI as i64),
    c("PCM_CAP_HIDDEN", PCM_CAP_HIDDEN as i64),
    c("PCM_CAP_FREERATE", PCM_CAP_FREERATE as i64),
    c("PCM_CAP_MODEM", PCM_CAP_MODEM as i64),
    c("PCM_CAP_DEFAULT", PCM_CAP_DEFAULT as i64),
    c("DSP_CAP_ADMASK", DSP_CAP_ADMASK as i64),
    c("DSP_CAP_ANALOGIN", DSP_CAP_ANALOGIN as i64),
    c("DSP_CAP_ANALOGOUT", DSP_CAP_ANALOGOUT as i64),
    c("DSP_CAP_BATCH", DSP_CAP_BATCH as i64),
    c("DSP_CAP_BIND", DSP_CAP_BIND as i64),
    c("DSP_CAP_COPROC", DSP_CAP_COPROC as i64),
    c("DSP_CAP_DEFAULT", DSP_CAP_DEFAULT as i64),
    c("DSP_CAP_DIGITALIN", DSP_CAP_DIGITALIN as i64),
    c("DSP_CAP_DIGITALOUT", DSP_CAP_DIGITALOUT as i64),
    c("DSP_CAP_DUPLEX", DSP_CAP_DUPLEX as i64),
    c("DSP_CAP_FREERATE", DSP_CAP_FREERATE as i64),
    c("DSP_CAP_HIDDEN", DSP_CAP_HIDDEN as i64),
    c("DSP_CAP_INPUT", DSP_CAP_INPUT as i64),
    c("DSP_CAP_MMAP", DSP_CAP_MMAP as i64),
    c("DSP_CAP_MODEM", DSP_CAP_MODEM as i64),
    c("DSP_CAP_MULTI", DSP_CAP_MULTI as i64),
    c("DSP_CAP_OUTPUT", DSP_CAP_OUTPUT as i64),
    c("DSP_CAP_REALTIME", DSP_CAP_REALTIME as i64),
    c("DSP_CAP_REVISION", DSP_CAP_REVISION as i64),
    c("DSP_CAP_SHADOW", DSP_CAP_SHADOW as i64),
    c("DSP_CAP_TRIGGER", DSP_CAP_TRIGGER as i64),
    c("DSP_CAP_VIRTUAL", DSP_CAP_VIRTUAL as i64),
    c("PCM_ENABLE_INPUT", PCM_ENABLE_INPUT as i64),
    c("PCM_ENABLE_OUTPUT", PCM_ENABLE_OUTPUT as i64),
    c("SOUND_MIXER_NRDEVICES", SOUND_MIXER_NRDEVICES as i64),
    c("SOUND_MIXER_VOLUME", SOUND_MIXER_VOLUME as i64),
    c("SOUND_MIXER_BASS", SOUND_MIXER_BASS as i64),
    c("SOUND_MIXER_TREBLE", SOUND_MIXER_TREBLE as i64),
    c("SOUND_MIXER_SYNTH", SOUND_MIXER_SYNTH as i64),
    c("SOUND_MIXER_PCM", SOUND_MIXER_PCM as i64),
    c("SOUND_MIXER_SPEAKER", SOUND_MIXER_SPEAKER as i64),
    c("SOUND_MIXER_LINE", SOUND_MIXER_LINE as i64),
    c("SOUND_MIXER_MIC", SOUND_MIXER_MIC as i64),
    c("SOUND_MIXER_CD", SOUND_MIXER_CD as i64),
    c("SOUND_MIXER_IMIX", SOUND_MIXER_IMIX as i64),
    c("SOUND_MIXER_ALTPCM", SOUND_MIXER_ALTPCM as i64),
    c("SOUND_MIXER_RECLEV", SOUND_MIXER_RECLEV as i64),
    c("SOUND_MIXER_IGAIN", SOUND_MIXER_IGAIN as i64),
    c("SOUND_MIXER_OGAIN", SOUND_MIXER_OGAIN as i64),
    c("SOUND_MIXER_LINE1", SOUND_MIXER_LINE1 as i64),
    c("SOUND_MIXER_LINE2", SOUND_MIXER_LINE2 as i64),
    c("SOUND_MIXER_LINE3", SOUND_MIXER_LINE3 as i64),
    c("SOUND_MIXER_DIGITAL1", SOUND_MIXER_DIGITAL1 as i64),
    c("SOUND_MIXER_DIGITAL2", SOUND_MIXER_DIGITAL2 as i64),
    c("SOUND_MIXER_DIGITAL3", SOUND_MIXER_DIGITAL3 as i64),
    c("SOUND_MIXER_PHONEIN", SOUND_MIXER_PHONEIN as i64),
    c("SOUND_MIXER_PHONEOUT", SOUND_MIXER_PHONEOUT as i64),
    c("SOUND_MIXER_VIDEO", SOUND_MIXER_VIDEO as i64),
    c("SOUND_MIXER_RADIO", SOUND_MIXER_RADIO as i64),
    c("SOUND_MIXER_MONITOR", SOUND_MIXER_MONITOR as i64),
    c("SOUND_ONOFF_MIN", SOUND_ONOFF_MIN as i64),
    c("SOUND_ONOFF_MAX", SOUND_ONOFF_MAX as i64),
    c("SOUND_MIXER_MUTE", SOUND_MIXER_MUTE as i64),
    c("SOUND_MIXER_ENHANCE", SOUND_MIXER_ENHANCE as i64),
    c("SOUND_MIXER_LOUD", SOUND_MIXER_LOUD as i64),
    c("SOUND_MIXER_NONE", SOUND_MIXER_NONE as i64),
    c("SOUND_MIXER_RECSRC", SOUND_MIXER_RECSRC as i64),
    c("SOUND_MIXER_DEVMASK", SOUND_MIXER_DEVMASK as i64),
    c("SOUND_MIXER_RECMASK", SOUND_MIXER_RECMASK as i64),
    c("SOUND_MIXER_CAPS", SOUND_MIXER_CAPS as i64),
    c("SOUND_CAP_EXCL_INPUT", SOUND_CAP_EXCL_INPUT as i64),
    c("SOUND_MIXER_STEREODEVS", SOUND_MIXER_STEREODEVS as i64),
    c("SOUND_MASK_VOLUME", SOUND_MASK_VOLUME as i64),
    c("SOUND_MASK_BASS", SOUND_MASK_BASS as i64),
    c("SOUND_MASK_TREBLE", SOUND_MASK_TREBLE as i64),
    c("SOUND_MASK_SYNTH", SOUND_MASK_SYNTH as i64),
    c("SOUND_MASK_PCM", SOUND_MASK_PCM as i64),
    c("SOUND_MASK_SPEAKER", SOUND_MASK_SPEAKER as i64),
    c("SOUND_MASK_LINE", SOUND_MASK_LINE as i64),
    c("SOUND_MASK_MIC", SOUND_MASK_MIC as i64),
    c("SOUND_MASK_CD", SOUND_MASK_CD as i64),
    c("SOUND_MASK_IMIX", SOUND_MASK_IMIX as i64),
    c("SOUND_MASK_ALTPCM", SOUND_MASK_ALTPCM as i64),
    c("SOUND_MASK_RECLEV", SOUND_MASK_RECLEV as i64),
    c("SOUND_MASK_IGAIN", SOUND_MASK_IGAIN as i64),
    c("SOUND_MASK_OGAIN", SOUND_MASK_OGAIN as i64),
    c("SOUND_MASK_LINE1", SOUND_MASK_LINE1 as i64),
    c("SOUND_MASK_LINE2", SOUND_MASK_LINE2 as i64),
    c("SOUND_MASK_LINE3", SOUND_MASK_LINE3 as i64),
    c("SOUND_MASK_DIGITAL1", SOUND_MASK_DIGITAL1 as i64),
    c("SOUND_MASK_DIGITAL2", SOUND_MASK_DIGITAL2 as i64),
    c("SOUND_MASK_DIGITAL3", SOUND_MASK_DIGITAL3 as i64),
    c("SOUND_MASK_PHONEIN", SOUND_MASK_PHONEIN as i64),
    c("SOUND_MASK_PHONEOUT", SOUND_MASK_PHONEOUT as i64),
    c("SOUND_MASK_RADIO", SOUND_MASK_RADIO as i64),
    c("SOUND_MASK_VIDEO", SOUND_MASK_VIDEO as i64),
    c("SOUND_MASK_MONITOR", SOUND_MASK_MONITOR as i64),
    c("SOUND_MASK_MUTE", SOUND_MASK_MUTE as i64),
    c("SOUND_MASK_ENHANCE", SOUND_MASK_ENHANCE as i64),
    c("SOUND_MASK_LOUD", SOUND_MASK_LOUD as i64),
    c("LEFT_CHN", LEFT_CHN as i64),
    c("RIGHT_CHN", RIGHT_CHN as i64),
    c("CHID_UNDEF", CHID_UNDEF as i64),
    c("CHID_L", CHID_L as i64),
    c("CHID_R", CHID_R as i64),
    c("CHID_C", CHID_C as i64),
    c("CHID_LFE", CHID_LFE as i64),
    c("CHID_LS", CHID_LS as i64),
    c("CHID_RS", CHID_RS as i64),
    c("CHID_LR", CHID_LR as i64),
    c("CHID_RR", CHID_RR as i64),
    c("CHNORDER_UNDEF", CHNORDER_UNDEF as i64),
    c("CHNORDER_NORMAL", CHNORDER_NORMAL as i64),
    c("DSP_BIND_QUERY", DSP_BIND_QUERY as i64),
    c("DSP_BIND_FRONT", DSP_BIND_FRONT as i64),
    c("DSP_BIND_SURR", DSP_BIND_SURR as i64),
    c("DSP_BIND_CENTER_LFE", DSP_BIND_CENTER_LFE as i64),
    c("DSP_BIND_HANDSET", DSP_BIND_HANDSET as i64),
    c("DSP_BIND_MIC", DSP_BIND_MIC as i64),
    c("DSP_BIND_MODEM1", DSP_BIND_MODEM1 as i64),
    c("DSP_BIND_MODEM2", DSP_BIND_MODEM2 as i64),
    c("DSP_BIND_I2S", DSP_BIND_I2S as i64),
    c("DSP_BIND_SPDIF", DSP_BIND_SPDIF as i64),
    c("DSP_BIND_REAR", DSP_BIND_REAR as i64),
    c("MIXT_DEVROOT", MIXT_DEVROOT as i64),
    c("MIXT_GROUP", MIXT_GROUP as i64),
    c("MIXT_ONOFF", MIXT_ONOFF as i64),
    c("MIXT_ENUM", MIXT_ENUM as i64),
    c("MIXT_MONOSLIDER", MIXT_MONOSLIDER as i64),
    c("MIXT_STEREOSLIDER", MIXT_STEREOSLIDER as i64),
    c("MIXT_MESSAGE", MIXT_MESSAGE as i64),
    c("MIXT_MONOVU", MIXT_MONOVU as i64),
    c("MIXT_STEREOVU", MIXT_STEREOVU as i64),
    c("MIXT_MONOPEAK", MIXT_MONOPEAK as i64),
    c("MIXT_STEREOPEAK", MIXT_STEREOPEAK as i64),
    c("MIXT_RADIOGROUP", MIXT_RADIOGROUP as i64),
    c("MIXT_MARKER", MIXT_MARKER as i64),
    c("MIXT_VALUE", MIXT_VALUE as i64),
    c("MIXT_HEXVALUE", MIXT_HEXVALUE as i64),
    c("MIXT_MONODB", MIXT_MONODB as i64),
    c("MIXT_STEREODB", MIXT_STEREODB as i64),
    c("MIXT_SLIDER", MIXT_SLIDER as i64),
    c("MIXT_3D", MIXT_3D as i64),
    c("MIXF_READABLE", MIXF_READABLE as i64),
    c("MIXF_WRITEABLE", MIXF_WRITEABLE as i64),
    c("MIXF_POLL", MIXF_POLL as i64),
    c("MIXF_HZ", MIXF_HZ as i64),
    c("MIXF_STRING", MIXF_STRING as i64),
    c("MIXF_DYNAMIC", MIXF_DYNAMIC as i64),
    c("MIXF_OKFAIL", MIXF_OKFAIL as i64),
    c("MIXF_FLAT", MIXF_FLAT as i64),
    c("MIXF_LEGACY", MIXF_LEGACY as i64),
    c("MIXEXT_SCOPE_MASK", MIXEXT_SCOPE_MASK as i64),
    c("MIXEXT_SCOPE_OTHER", MIXEXT_SCOPE_OTHER as i64),
    c("MIXEXT_SCOPE_INPUT", MIXEXT_SCOPE_INPUT as i64),
    c("MIXEXT_SCOPE_OUTPUT", MIXEXT_SCOPE_OUTPUT as i64),
    c("MIXEXT_SCOPE_MONITOR", MIXEXT_SCOPE_MONITOR as i64),
    c("MIXEXT_SCOPE_RECSWITCH", MIXEXT_SCOPE_RECSWITCH as i64),
    c("OPEN_READ", OPEN_READ as i64),
    c("OPEN_WRITE", OPEN_WRITE as i64),
    c("MIXER_CAP_VIRTUAL", MIXER_CAP_VIRTUAL as i64),
    c("MIDI_CAP_MPU401", MIDI_CAP_MPU401 as i64),
    c("MIDI_CAP_INPUT", MIDI_CAP_INPUT as i64),
    c("MIDI_CAP_OUTPUT", MIDI_CAP_OUTPUT as i64),
    c("MIDI_CAP_VIRTUAL", MIDI_CAP_VIRTUAL as i64),
    c("MIDI_CAP_MTCINPUT", MIDI_CAP_MTCINPUT as i64),
    c("MIDI_CAP_CLIENT", MIDI_CAP_CLIENT as i64),
    c("MIDI_CAP_SERVER", MIDI_CAP_SERVER as i64),
    c("MIDI_CAP_INTERNAL", MIDI_CAP_INTERNAL as i64),
    c("MIDI_CAP_EXTERNAL", MIDI_CAP_EXTERNAL as i64),
    c("MIDI_CAP_PTOP", MIDI_CAP_PTOP as i64),
    c("MIDI_CAP_MTC", MIDI_CAP_MTC as i64),
    c("OPEN_READWRITE", OPEN_READWRITE as i64),
    c("MIDI_CAP_INOUT", MIDI_CAP_INOUT as i64),
    c("SOUND_MIXER_READ_VOLUME", SOUND_MIXER_READ_VOLUME as i64),
    c("SOUND_MIXER_READ_BASS", SOUND_MIXER_READ_BASS as i64),
    c("SOUND_MIXER_READ_TREBLE", SOUND_MIXER_READ_TREBLE as i64),
    c("SOUND_MIXER_READ_SYNTH", SOUND_MIXER_READ_SYNTH as i64),
    c("SOUND_MIXER_READ_PCM", SOUND_MIXER_READ_PCM as i64),
    c("SOUND_MIXER_READ_SPEAKER", SOUND_MIXER_READ_SPEAKER as i64),
    c("SOUND_MIXER_READ_LINE", SOUND_MIXER_READ_LINE as i64),
    c("SOUND_MIXER_READ_MIC", SOUND_MIXER_READ_MIC as i64),
    c("SOUND_MIXER_READ_CD", SOUND_MIXER_READ_CD as i64),
    c("SOUND_MIXER_READ_IMIX", SOUND_MIXER_READ_IMIX as i64),
    c("SOUND_MIXER_READ_ALTPCM", SOUND_MIXER_READ_ALTPCM as i64),
    c("SOUND_MIXER_READ_RECLEV", SOUND_MIXER_READ_RECLEV as i64),
    c("SOUND_MIXER_READ_IGAIN", SOUND_MIXER_READ_IGAIN as i64),
    c("SOUND_MIXER_READ_OGAIN", SOUND_MIXER_READ_OGAIN as i64),
    c("SOUND_MIXER_READ_LINE1", SOUND_MIXER_READ_LINE1 as i64),
    c("SOUND_MIXER_READ_LINE2", SOUND_MIXER_READ_LINE2 as i64),
    c("SOUND_MIXER_READ_LINE3", SOUND_MIXER_READ_LINE3 as i64),
    c(
        "SOUND_MIXER_READ_DIGITAL1",
        SOUND_MIXER_READ_DIGITAL1 as i64,
    ),
    c(
        "SOUND_MIXER_READ_DIGITAL2",
        SOUND_MIXER_READ_DIGITAL2 as i64,
    ),
    c(
        "SOUND_MIXER_READ_DIGITAL3",
        SOUND_MIXER_READ_DIGITAL3 as i64,
    ),
    c("SOUND_MIXER_READ_PHONEIN", SOUND_MIXER_READ_PHONEIN as i64),
    c(
        "SOUND_MIXER_READ_PHONEOUT",
        SOUND_MIXER_READ_PHONEOUT as i64,
    ),
    c("SOUND_MIXER_READ_RADIO", SOUND_MIXER_READ_RADIO as i64),
    c("SOUND_MIXER_READ_VIDEO", SOUND_MIXER_READ_VIDEO as i64),
    c("SOUND_MIXER_READ_MONITOR", SOUND_MIXER_READ_MONITOR as i64),
    c("SOUND_MIXER_READ_MUTE", SOUND_MIXER_READ_MUTE as i64),
    c("SOUND_MIXER_READ_ENHANCE", SOUND_MIXER_READ_ENHANCE as i64),
    c("SOUND_MIXER_READ_LOUD", SOUND_MIXER_READ_LOUD as i64),
    c("SOUND_MIXER_READ_RECSRC", SOUND_MIXER_READ_RECSRC as i64),
    c("SOUND_MIXER_READ_DEVMASK", SOUND_MIXER_READ_DEVMASK as i64),
    c("SOUND_MIXER_READ_RECMASK", SOUND_MIXER_READ_RECMASK as i64),
    c(
        "SOUND_MIXER_READ_STEREODEVS",
        SOUND_MIXER_READ_STEREODEVS as i64,
    ),
    c("SOUND_MIXER_READ_CAPS", SOUND_MIXER_READ_CAPS as i64),
    c("SOUND_MIXER_WRITE_VOLUME", SOUND_MIXER_WRITE_VOLUME as i64),
    c("SOUND_MIXER_WRITE_BASS", SOUND_MIXER_WRITE_BASS as i64),
    c("SOUND_MIXER_WRITE_TREBLE", SOUND_MIXER_WRITE_TREBLE as i64),
    c("SOUND_MIXER_WRITE_SYNTH", SOUND_MIXER_WRITE_SYNTH as i64),
    c("SOUND_MIXER_WRITE_PCM", SOUND_MIXER_WRITE_PCM as i64),
    c(
        "SOUND_MIXER_WRITE_SPEAKER",
        SOUND_MIXER_WRITE_SPEAKER as i64,
    ),
    c("SOUND_MIXER_WRITE_LINE", SOUND_MIXER_WRITE_LINE as i64),
    c("SOUND_MIXER_WRITE_MIC", SOUND_MIXER_WRITE_MIC as i64),
    c("SOUND_MIXER_WRITE_CD", SOUND_MIXER_WRITE_CD as i64),
    c("SOUND_MIXER_WRITE_IMIX", SOUND_MIXER_WRITE_IMIX as i64),
    c("SOUND_MIXER_WRITE_ALTPCM", SOUND_MIXER_WRITE_ALTPCM as i64),
    c("SOUND_MIXER_WRITE_RECLEV", SOUND_MIXER_WRITE_RECLEV as i64),
    c("SOUND_MIXER_WRITE_IGAIN", SOUND_MIXER_WRITE_IGAIN as i64),
    c("SOUND_MIXER_WRITE_OGAIN", SOUND_MIXER_WRITE_OGAIN as i64),
    c("SOUND_MIXER_WRITE_LINE1", SOUND_MIXER_WRITE_LINE1 as i64),
    c("SOUND_MIXER_WRITE_LINE2", SOUND_MIXER_WRITE_LINE2 as i64),
    c("SOUND_MIXER_WRITE_LINE3", SOUND_MIXER_WRITE_LINE3 as i64),
    c(
        "SOUND_MIXER_WRITE_DIGITAL1",
        SOUND_MIXER_WRITE_DIGITAL1 as i64,
    ),
    c(
        "SOUND_MIXER_WRITE_DIGITAL2",
        SOUND_MIXER_WRITE_DIGITAL2 as i64,
    ),
    c(
        "SOUND_MIXER_WRITE_DIGITAL3",
        SOUND_MIXER_WRITE_DIGITAL3 as i64,
    ),
    c(
        "SOUND_MIXER_WRITE_PHONEIN",
        SOUND_MIXER_WRITE_PHONEIN as i64,
    ),
    c(
        "SOUND_MIXER_WRITE_PHONEOUT",
        SOUND_MIXER_WRITE_PHONEOUT as i64,
    ),
    c("SOUND_MIXER_WRITE_RADIO", SOUND_MIXER_WRITE_RADIO as i64),
    c("SOUND_MIXER_WRITE_VIDEO", SOUND_MIXER_WRITE_VIDEO as i64),
    c(
        "SOUND_MIXER_WRITE_MONITOR",
        SOUND_MIXER_WRITE_MONITOR as i64,
    ),
    c("SOUND_MIXER_WRITE_MUTE", SOUND_MIXER_WRITE_MUTE as i64),
    c(
        "SOUND_MIXER_WRITE_ENHANCE",
        SOUND_MIXER_WRITE_ENHANCE as i64,
    ),
    c("SOUND_MIXER_WRITE_LOUD", SOUND_MIXER_WRITE_LOUD as i64),
    c("SOUND_MIXER_WRITE_RECSRC", SOUND_MIXER_WRITE_RECSRC as i64),
    c("AIONWRITE", AIONWRITE as i64),
    c("AIOGSIZE", AIOGSIZE as i64),
    c("AIOSSIZE", AIOSSIZE as i64),
    c("AIOGFMT", AIOGFMT as i64),
    c("AIOSFMT", AIOSFMT as i64),
    c("AIOGMIX", AIOGMIX as i64),
    c("AIOSMIX", AIOSMIX as i64),
    c("AIOSTOP", AIOSTOP as i64),
    c("AIOSYNC", AIOSYNC as i64),
    c("AIOGCAP", AIOGCAP as i64),
    c("SNDCTL_DSP_HALT", SNDCTL_DSP_HALT as i64),
    c("SNDCTL_DSP_RESET", SNDCTL_DSP_RESET as i64),
    c("SNDCTL_DSP_SYNC", SNDCTL_DSP_SYNC as i64),
    c("SNDCTL_DSP_SPEED", SNDCTL_DSP_SPEED as i64),
    c("SNDCTL_DSP_STEREO", SNDCTL_DSP_STEREO as i64),
    c("SNDCTL_DSP_GETBLKSIZE", SNDCTL_DSP_GETBLKSIZE as i64),
    c("SNDCTL_DSP_SETBLKSIZE", SNDCTL_DSP_SETBLKSIZE as i64),
    c("SNDCTL_DSP_SETFMT", SNDCTL_DSP_SETFMT as i64),
    c("SOUND_PCM_WRITE_CHANNELS", SOUND_PCM_WRITE_CHANNELS as i64),
    c("SNDCTL_DSP_CHANNELS", SNDCTL_DSP_CHANNELS as i64),
    c("SOUND_PCM_WRITE_FILTER", SOUND_PCM_WRITE_FILTER as i64),
    c("SNDCTL_DSP_POST", SNDCTL_DSP_POST as i64),
    c("SNDCTL_DSP_SUBDIVIDE", SNDCTL_DSP_SUBDIVIDE as i64),
    c("SNDCTL_DSP_SETFRAGMENT", SNDCTL_DSP_SETFRAGMENT as i64),
    c("SNDCTL_DSP_GETFMTS", SNDCTL_DSP_GETFMTS as i64),
    c("SNDCTL_DSP_GETOSPACE", SNDCTL_DSP_GETOSPACE as i64),
    c("SNDCTL_DSP_GETISPACE", SNDCTL_DSP_GETISPACE as i64),
    c("SNDCTL_DSP_NONBLOCK", SNDCTL_DSP_NONBLOCK as i64),
    c("SNDCTL_DSP_GETCAPS", SNDCTL_DSP_GETCAPS as i64),
    c("SNDCTL_DSP_GETTRIGGER", SNDCTL_DSP_GETTRIGGER as i64),
    c("SNDCTL_DSP_SETTRIGGER", SNDCTL_DSP_SETTRIGGER as i64),
    c("SNDCTL_DSP_GETIPTR", SNDCTL_DSP_GETIPTR as i64),
    c("SNDCTL_DSP_GETOPTR", SNDCTL_DSP_GETOPTR as i64),
    c("SNDCTL_DSP_MAPINBUF", SNDCTL_DSP_MAPINBUF as i64),
    c("SNDCTL_DSP_MAPOUTBUF", SNDCTL_DSP_MAPOUTBUF as i64),
    c("SNDCTL_DSP_SETSYNCRO", SNDCTL_DSP_SETSYNCRO as i64),
    c("SNDCTL_DSP_SETDUPLEX", SNDCTL_DSP_SETDUPLEX as i64),
    c("SNDCTL_DSP_GETODELAY", SNDCTL_DSP_GETODELAY as i64),
    c("SOUND_PCM_READ_RATE", SOUND_PCM_READ_RATE as i64),
    c("SOUND_PCM_READ_CHANNELS", SOUND_PCM_READ_CHANNELS as i64),
    c("SOUND_PCM_READ_BITS", SOUND_PCM_READ_BITS as i64),
    c("SOUND_PCM_READ_FILTER", SOUND_PCM_READ_FILTER as i64),
    c("SOUND_MIXER_INFO", SOUND_MIXER_INFO as i64),
    c("SNDCTL_DSP_SAMPLESIZE", SNDCTL_DSP_SAMPLESIZE as i64),
    c("SOUND_PCM_WRITE_BITS", SOUND_PCM_WRITE_BITS as i64),
    c("SOUND_PCM_SETFMT", SOUND_PCM_SETFMT as i64),
    c("SOUND_PCM_WRITE_RATE", SOUND_PCM_WRITE_RATE as i64),
    c("SOUND_PCM_POST", SOUND_PCM_POST as i64),
    c("SOUND_PCM_RESET", SOUND_PCM_RESET as i64),
    c("SOUND_PCM_SYNC", SOUND_PCM_SYNC as i64),
    c("SOUND_PCM_SUBDIVIDE", SOUND_PCM_SUBDIVIDE as i64),
    c("SOUND_PCM_SETFRAGMENT", SOUND_PCM_SETFRAGMENT as i64),
    c("SOUND_PCM_GETFMTS", SOUND_PCM_GETFMTS as i64),
    c("SOUND_PCM_GETOSPACE", SOUND_PCM_GETOSPACE as i64),
    c("SOUND_PCM_GETISPACE", SOUND_PCM_GETISPACE as i64),
    c("SOUND_PCM_NONBLOCK", SOUND_PCM_NONBLOCK as i64),
    c("SOUND_PCM_GETCAPS", SOUND_PCM_GETCAPS as i64),
    c("SOUND_PCM_GETTRIGGER", SOUND_PCM_GETTRIGGER as i64),
    c("SOUND_PCM_SETTRIGGER", SOUND_PCM_SETTRIGGER as i64),
    c("SOUND_PCM_SETSYNCRO", SOUND_PCM_SETSYNCRO as i64),
    c("SOUND_PCM_GETIPTR", SOUND_PCM_GETIPTR as i64),
    c("SOUND_PCM_GETOPTR", SOUND_PCM_GETOPTR as i64),
    c("SOUND_PCM_MAPINBUF", SOUND_PCM_MAPINBUF as i64),
    c("SOUND_PCM_MAPOUTBUF", SOUND_PCM_MAPOUTBUF as i64),
    c("SNDCTL_DSP_GETPLAYVOL", SNDCTL_DSP_GETPLAYVOL as i64),
    c("SNDCTL_DSP_SETPLAYVOL", SNDCTL_DSP_SETPLAYVOL as i64),
    c("SNDCTL_DSP_GETERROR", SNDCTL_DSP_GETERROR as i64),
    c("SNDCTL_DSP_SYNCGROUP", SNDCTL_DSP_SYNCGROUP as i64),
    c("SNDCTL_DSP_SYNCSTART", SNDCTL_DSP_SYNCSTART as i64),
    c("SNDCTL_DSP_COOKEDMODE", SNDCTL_DSP_COOKEDMODE as i64),
    c("SNDCTL_DSP_SILENCE", SNDCTL_DSP_SILENCE as i64),
    c("SNDCTL_DSP_SKIP", SNDCTL_DSP_SKIP as i64),
    c("SNDCTL_DSP_HALT_INPUT", SNDCTL_DSP_HALT_INPUT as i64),
    c("SNDCTL_DSP_RESET_INPUT", SNDCTL_DSP_RESET_INPUT as i64),
    c("SNDCTL_DSP_HALT_OUTPUT", SNDCTL_DSP_HALT_OUTPUT as i64),
    c("SNDCTL_DSP_RESET_OUTPUT", SNDCTL_DSP_RESET_OUTPUT as i64),
    c("SNDCTL_DSP_LOW_WATER", SNDCTL_DSP_LOW_WATER as i64),
    c("SNDCTL_DSP_CURRENT_IPTR", SNDCTL_DSP_CURRENT_IPTR as i64),
    c("SNDCTL_DSP_CURRENT_OPTR", SNDCTL_DSP_CURRENT_OPTR as i64),
    c(
        "SNDCTL_DSP_GET_RECSRC_NAMES",
        SNDCTL_DSP_GET_RECSRC_NAMES as i64,
    ),
    c("SNDCTL_DSP_GET_RECSRC", SNDCTL_DSP_GET_RECSRC as i64),
    c("SNDCTL_DSP_SET_RECSRC", SNDCTL_DSP_SET_RECSRC as i64),
    c(
        "SNDCTL_DSP_GET_PLAYTGT_NAMES",
        SNDCTL_DSP_GET_PLAYTGT_NAMES as i64,
    ),
    c("SNDCTL_DSP_GET_PLAYTGT", SNDCTL_DSP_GET_PLAYTGT as i64),
    c("SNDCTL_DSP_SET_PLAYTGT", SNDCTL_DSP_SET_PLAYTGT as i64),
    c("SNDCTL_DSP_GETRECVOL", SNDCTL_DSP_GETRECVOL as i64),
    c("SNDCTL_DSP_SETRECVOL", SNDCTL_DSP_SETRECVOL as i64),
    c("SNDCTL_DSP_GET_CHNORDER", SNDCTL_DSP_GET_CHNORDER as i64),
    c("SNDCTL_DSP_SET_CHNORDER", SNDCTL_DSP_SET_CHNORDER as i64),
    c("SNDCTL_DSP_GETIPEAKS", SNDCTL_DSP_GETIPEAKS as i64),
    c("SNDCTL_DSP_GETOPEAKS", SNDCTL_DSP_GETOPEAKS as i64),
    c("SNDCTL_DSP_POLICY", SNDCTL_DSP_POLICY as i64),
    c(
        "SNDCTL_DSP_GETCHANNELMASK",
        SNDCTL_DSP_GETCHANNELMASK as i64,
    ),
    c("SNDCTL_DSP_BIND_CHANNEL", SNDCTL_DSP_BIND_CHANNEL as i64),
    c("OSS_GETVERSION", OSS_GETVERSION as i64),
    c("SNDCTL_SYSINFO", SNDCTL_SYSINFO as i64),
    c("OSS_SYSINFO", OSS_SYSINFO as i64),
    c("SNDCTL_MIX_NRMIX", SNDCTL_MIX_NRMIX as i64),
    c("SNDCTL_MIX_NREXT", SNDCTL_MIX_NREXT as i64),
    c("SNDCTL_MIX_EXTINFO", SNDCTL_MIX_EXTINFO as i64),
    c("SNDCTL_MIX_READ", SNDCTL_MIX_READ as i64),
    c("SNDCTL_MIX_WRITE", SNDCTL_MIX_WRITE as i64),
    c("SNDCTL_AUDIOINFO", SNDCTL_AUDIOINFO as i64),
    c("SNDCTL_MIX_ENUMINFO", SNDCTL_MIX_ENUMINFO as i64),
    c("SNDCTL_MIDIINFO", SNDCTL_MIDIINFO as i64),
    c("SNDCTL_MIXERINFO", SNDCTL_MIXERINFO as i64),
    c("SNDCTL_CARDINFO", SNDCTL_CARDINFO as i64),
    c("SNDCTL_ENGINEINFO", SNDCTL_ENGINEINFO as i64),
    c("SNDCTL_AUDIOINFO_EX", SNDCTL_AUDIOINFO_EX as i64),
    c("SNDCTL_SETSONG", SNDCTL_SETSONG as i64),
    c("SNDCTL_GETSONG", SNDCTL_GETSONG as i64),
    c("SNDCTL_SETNAME", SNDCTL_SETNAME as i64),
    c("SNDCTL_SETLABEL", SNDCTL_SETLABEL as i64),
    c("SNDCTL_GETLABEL", SNDCTL_GETLABEL as i64),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ioctl::param_len;

    #[test]
    fn dsp_request_numbers() {
        // `_IOWR('P', 2, int)`, `_IO('P', 0)`, `_IOR('P', 4, int)`.
        assert_eq!(SNDCTL_DSP_SPEED, 0xc004_5002);
        assert_eq!(SNDCTL_DSP_HALT, 0x2000_5000);
        assert_eq!(SNDCTL_DSP_RESET, SNDCTL_DSP_HALT);
        assert_eq!(SNDCTL_DSP_GETBLKSIZE, 0x4004_5004);
        assert_eq!(SNDCTL_DSP_SETBLKSIZE, 0x8004_5004);
        assert_eq!(SNDCTL_DSP_SETFMT, 0xc004_5005);
        assert_eq!(SNDCTL_DSP_CHANNELS, 0xc004_5006);
        assert_eq!(SNDCTL_DSP_GETOSPACE, 0x4010_500c);
        assert_eq!(SNDCTL_DSP_GETOPTR, 0x400c_5012);
        assert_eq!(SNDCTL_DSP_GETCAPS, 0x4004_500f);
        assert_eq!(SNDCTL_DSP_SETTRIGGER, 0x8004_5010);
        assert_eq!(SNDCTL_DSP_GETTRIGGER, 0x4004_5010);
        assert_eq!(SNDCTL_DSP_HALT_OUTPUT, 0x2000_5022);
        assert_eq!(SNDCTL_DSP_LOW_WATER, 0x8004_5022);
        assert_eq!(SNDCTL_DSP_GETIPEAKS, 0x4100_502b);
    }

    #[test]
    fn read_and_write_sides_differ_only_in_direction() {
        assert_eq!(SOUND_PCM_READ_RATE, 0x4004_5002);
        assert_eq!(SOUND_PCM_READ_BITS, 0x4004_5005);
        assert_eq!(SOUND_PCM_WRITE_RATE, SNDCTL_DSP_SPEED);
        assert_eq!(SOUND_PCM_WRITE_BITS, SNDCTL_DSP_SETFMT);
        assert_eq!(SNDCTL_DSP_GETPLAYVOL ^ SNDCTL_DSP_SETPLAYVOL, IOC_IN);
        assert_eq!(SNDCTL_DSP_GET_RECSRC ^ SNDCTL_DSP_SET_RECSRC, IOC_IN);
    }

    #[test]
    fn mixer_requests() {
        assert_eq!(SOUND_MIXER_READ_VOLUME, 0x4004_4d00);
        assert_eq!(SOUND_MIXER_WRITE_VOLUME, 0xc004_4d00);
        assert_eq!(SOUND_MIXER_READ_DEVMASK, 0x4004_4dfe);
        assert_eq!(SOUND_MIXER_READ_RECSRC, 0x4004_4dff);
        assert_eq!(SOUND_MIXER_WRITE_RECSRC, 0xc004_4dff);
        assert_eq!(mixer_read(SOUND_MIXER_PCM), SOUND_MIXER_READ_PCM);
        assert_eq!(mixer_write(SOUND_MIXER_MIC), SOUND_MIXER_WRITE_MIC);
        assert_eq!(OSS_GETVERSION, 0x4004_4d76);
        assert_eq!(SOUND_MIXER_INFO, 0x405c_4d65);
        assert_eq!(SOUND_MASK_LOUD, 1 << 30);
        assert_eq!(SOUND_MASK_MONITOR, 1 << 24);
        assert_eq!(SOUND_DEVICE_NAMES[SOUND_MIXER_PCM as usize], "pcm");
        assert_eq!(SOUND_DEVICE_LABELS[SOUND_MIXER_MONITOR as usize], "Monitor");
    }

    #[test]
    fn oss4_requests() {
        assert_eq!(param_len(SNDCTL_SYSINFO) as usize, size_of::<OssSysinfo>());
        assert_eq!(SNDCTL_SYSINFO, 0x4000_0000 | (1248 << 16) | 0x5801);
        assert_eq!(
            param_len(SNDCTL_AUDIOINFO) as usize,
            size_of::<OssAudioinfo>()
        );
        assert_eq!(SNDCTL_ENGINEINFO ^ SNDCTL_AUDIOINFO, 12 ^ 7);
        assert_eq!(SNDCTL_AUDIOINFO_EX & 0xff, 13);
    }

    #[test]
    fn structure_sizes() {
        assert_eq!(size_of::<AudioBufInfo>(), 16);
        assert_eq!(size_of::<CountInfo>(), 12);
        assert_eq!(size_of::<BuffmemDesc>(), 16);
        assert_eq!(size_of::<AudioErrinfo>(), 112);
        assert_eq!(size_of::<OssSyncgroup>(), 72);
        assert_eq!(size_of::<OssCount>(), 144);
        assert_eq!(size_of::<MixerInfo>(), 92);
        assert_eq!(size_of::<OssSysinfo>(), 1248);
        assert_eq!(size_of::<OssAudioinfo>(), 1180);
        assert_eq!(size_of::<OssMixerinfo>(), 1136);
        assert_eq!(size_of::<OssCardInfo>(), 1176);
        assert_eq!(size_of::<OssMixerEnuminfo>(), 3528);
    }

    #[test]
    fn formats_and_capabilities() {
        assert_eq!(AFMT_S16_LE, 0x10);
        assert_eq!(AFMT_S16_NE, AFMT_S16_LE);
        assert_eq!(AFMT_S32_OE, AFMT_S32_BE);
        assert_eq!(AFMT_FLOAT, AFMT_F32_LE);
        assert_eq!(AFMT_FULLDUPLEX, 0x8000_0000);
        assert_eq!(DSP_CAP_OUTPUT, PCM_CAP_OUTPUT);
        assert_eq!(PCM_CAP_ADMASK, 0x00f0_0000);
        assert_eq!(PCM_ENABLE_OUTPUT, 2);
        assert_eq!(OPEN_READWRITE, 3);
        assert_eq!(CHNORDER_NORMAL, 0x8765_4321);
        assert_eq!(SOUND_MIXER_NRDEVICES, 25);
    }

    #[test]
    fn zeroed_is_all_zero() {
        let z = OssAudioinfo::zeroed();
        assert_eq!(z.dev, 0);
        assert!(z.rates.iter().all(|&r| r == 0));
        assert_eq!(OssMixerEnuminfo::zeroed().strings[2999], 0);
    }
}
