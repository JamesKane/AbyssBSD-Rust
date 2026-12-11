// SPDX-License-Identifier: BSD-2-Clause
//! The engine under a device that is a loop in a test: results the recorded FreeBSD 15.1 gave
//! (tests/corpus/freebsd/sound/soundreq-*.txt) and the cycle's arithmetic.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};

use abi::errno::Errno;
use abi::soundcard as sc;
use pcm::format::{Format, SampleFormat};

use crate::dsp::Dsp;
use crate::ioctl::{self, Outcome};
use crate::mixer::MixerSpec;
use crate::pcm::{HwSpec, Pcm, PcmConfig, Waker};

struct Count(AtomicU32);

impl Waker for Count {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn device() -> Arc<Pcm> {
    Pcm::new(PcmConfig {
        unit: 0,
        desc: String::from("Dummy Audio Device"),
        status: String::from("on nexus0"),
        hw: HwSpec {
            min_rate: 1,
            max_rate: 2_016_000,
            formats: 0x11010,
            min_channels: 2,
            max_channels: 2,
        },
        mixer: MixerSpec {
            devmask: 0x811,
            recmask: 0x800,
            stereodevs: 0x811,
            caps: 0x811,
            multiple_sources: false,
            recsrc: 0x800,
            initial: 75,
        },
        mix_format: Format::new(SampleFormat::S16Le, 2),
        mix_rate: 48000,
        alias: None,
        attach_info: String::new(),
        hw_buffer: (2048, 1024),
    })
}

fn open(p: &Arc<Pcm>, read: bool, write: bool) -> (Arc<Dsp>, Arc<Count>) {
    let w = Arc::new(Count(AtomicU32::new(0)));
    (p.open(read, write, w.clone()), w)
}

fn ioc(d: &Arc<Dsp>, req: u32, v: i32) -> Result<i32, Errno> {
    let mut a = v.to_ne_bytes();
    ioctl::dsp_node(d, req, &mut a)?;
    Ok(i32::from_ne_bytes(a))
}

#[test]
fn recorded_defaults() {
    let p = device();
    let (d, _) = open(&p, true, true);
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_GETFMTS, 0), Ok(0x300f_f1fb));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_GETCAPS, 0), Ok(0x43300));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SETFMT, 0), Ok(0x10));
    assert_eq!(ioc(&d, sc::SOUND_PCM_READ_RATE, 0), Ok(48000));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_GETBLKSIZE, 0), Ok(0x400));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SPEED, 0), Err(Errno::EINVAL));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SPEED, -1), Err(Errno::E2BIG));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SPEED, 1), Ok(1));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_CHANNELS, 100), Ok(8));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_CHANNELS, -1), Err(Errno::EINVAL));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_STEREO, 2), Ok(1));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SETFMT, 0x18), Err(Errno::EINVAL));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SETFMT, 0x400), Err(Errno::ENODEV));
}

#[test]
fn recorded_geometry() {
    let p = device();
    let (d, _) = open(&p, false, true);
    assert_eq!(
        ioc(&d, sc::SNDCTL_DSP_SETFRAGMENT, 0x7fff_0001),
        Ok(0x2000_0004)
    );
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_GETBLKSIZE, 0), Ok(16));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SUBDIVIDE, 4), Err(Errno::EINVAL));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_POLICY, 10), Ok(10));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_POLICY, -1), Err(Errno::EIO));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_GETBLKSIZE, 0), Ok(0x10000));
    let mut a = [0u8; 16];
    ioctl::dsp_node(&d, sc::SNDCTL_DSP_GETOSPACE, &mut a).unwrap();
    let v = |a: &[u8; 16], i: usize| i32::from_ne_bytes(a[i * 4..i * 4 + 4].try_into().unwrap());
    assert_eq!(
        (v(&a, 0), v(&a, 1), v(&a, 2), v(&a, 3)),
        (2, 2, 65536, 131_072)
    );
    let (d2, _) = open(&p, false, true);
    assert_eq!(
        ioc(&d2, sc::SNDCTL_DSP_SETFRAGMENT, (2 << 16) | 14),
        Ok((2 << 16) | 14)
    );
    ioctl::dsp_node(&d2, sc::SNDCTL_DSP_GETOSPACE, &mut a).unwrap();
    assert_eq!(v(&a, 3), 32768);
}

#[test]
fn a_write_plays_into_the_mix() {
    let p = device();
    let (d, w) = open(&p, false, true);
    // Samples of a ramp, left and right equal.
    let frames = 1024;
    let mut data = alloc::vec::Vec::new();
    for i in 0..frames {
        let s = (i as i16) * 16;
        data.extend_from_slice(&s.to_le_bytes());
        data.extend_from_slice(&s.to_le_bytes());
    }
    assert_eq!(d.write(&data), Ok(data.len()));
    // The first write started it.
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_GETTRIGGER, 0), Ok(2));
    let mut out = alloc::vec![0i32; frames * 2];
    assert_eq!(p.cycle(frames, &mut out, None), frames);
    // Louder than nothing, in step with the ramp, and quieter than the source (volume 75).
    assert_eq!(out[0], 0);
    assert!(out[2 * 500] > 0 && out[2 * 500] == out[2 * 500 + 1]);
    assert!(i64::from(out[2 * 1000]) < i64::from(1000i16 * 16) << 16);
    assert!(d.drained());
    assert!(w.0.load(Ordering::Relaxed) > 0);
}

#[test]
fn an_empty_channel_underruns_into_silence() {
    let p = device();
    let (d, _) = open(&p, false, true);
    d.write(&[0u8; 4096]).unwrap();
    let mut out = alloc::vec![7i32; 2048 * 2];
    p.cycle(2048, &mut out, None);
    let mut a = [0u8; 64];
    ioctl::dsp_node(&d, sc::SNDCTL_DSP_GETERROR, &mut a).unwrap();
    assert_eq!(i32::from_ne_bytes(a[0..4].try_into().unwrap()), 1);
    assert!(out.iter().all(|&s| s == 0));
}

#[test]
fn a_disabled_trigger_keeps_it_quiet() {
    let p = device();
    let (d, _) = open(&p, false, true);
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SETTRIGGER, 0), Ok(0));
    assert_eq!(d.write(&[1u8; 8192]), Ok(8192));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_GETTRIGGER, 0), Ok(0));
    assert_eq!(d.write(&[1u8; 8]), Ok(0));
    assert!(!d.writable());
}

#[test]
fn no_format_change_once_started() {
    let p = device();
    let (d, _) = open(&p, false, true);
    d.write(&[0u8; 16]).unwrap();
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SETFMT, 8), Err(Errno::EINVAL));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SPEED, 22050), Err(Errno::EINVAL));
    assert_eq!(
        ioctl::dsp_node(&d, sc::SNDCTL_DSP_SYNC, &mut []),
        Ok(Outcome::Sync)
    );
    d.sync_done();
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SETFMT, 8), Ok(8));
}

#[test]
fn rate_conversion_keeps_the_length() {
    let p = device();
    let (d, _) = open(&p, false, true);
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SPEED, 24000), Ok(24000));
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_CHANNELS, 1), Ok(1));
    assert_eq!(
        ioc(&d, sc::SNDCTL_DSP_SETFRAGMENT, (8 << 16) | 12),
        Ok((8 << 16) | 12)
    );
    // 0.1 s of 24 kHz mono is 2400 frames, 4800 bytes.
    assert_eq!(d.write(&[0x40u8; 4800]), Ok(4800));
    let mut out = alloc::vec![0i32; 4800 * 2];
    let mut total = 0;
    for _ in 0..5 {
        total += p.cycle(960, &mut out, None);
    }
    assert_eq!(total, 4800);
    assert!(d.drained());
}

#[test]
fn capture_is_silence_with_the_right_length() {
    let p = device();
    let (d, _) = open(&p, true, false);
    let mut buf = [0xffu8; 64];
    assert_eq!(d.read(&mut buf), Ok(0));
    let mut out = alloc::vec![0i32; 960 * 2];
    p.cycle(960, &mut out, None);
    let mut big = alloc::vec![0xffu8; 8192];
    let n = d.read(&mut big).unwrap();
    assert_eq!(n, 960 * 4);
    assert!(big[..n].iter().all(|&b| b == 0));
    assert_eq!(d.write(&[0; 4]), Err(Errno::EBADF));
}

#[test]
fn a_mapped_playback_buffer_plays_whatever_is_in_it() {
    let p = device();
    let (d, _) = open(&p, false, true);
    let (mem, size) = d.map(1).unwrap();
    assert!(size >= 8192);
    mem.write_at(0, &[0x00, 0x10, 0x00, 0x10]);
    assert_eq!(ioc(&d, sc::SNDCTL_DSP_SETTRIGGER, 2), Ok(2));
    let mut out = alloc::vec![0i32; 8];
    p.cycle(4, &mut out, None);
    assert!(out[0] > 0);
    assert_eq!(d.write(&[0; 4]), Err(Errno::EINVAL));
}

#[test]
fn mixer_matches_the_recording() {
    let p = device();
    let m = |req: u32, v: i32| {
        let mut a = v.to_ne_bytes();
        ioctl::mixer_node(&p, req, &mut a).map(|()| u32::from_ne_bytes(a))
    };
    assert_eq!(m(sc::SOUND_MIXER_READ_DEVMASK, 0), Ok(0x811));
    assert_eq!(m(sc::mixer_read(sc::SOUND_MIXER_PCM), 0), Ok(0x4b4b));
    assert_eq!(
        m(sc::mixer_read(sc::SOUND_MIXER_BASS), 0),
        Err(Errno::ENXIO)
    );
    assert_eq!(
        m(sc::mixer_write(sc::SOUND_MIXER_VOLUME), 0xffff),
        Ok(0xffff)
    );
    assert_eq!(m(sc::mixer_read(sc::SOUND_MIXER_VOLUME), 0), Ok(0x6464));
    assert_eq!(m(sc::SOUND_MIXER_WRITE_RECSRC, 0x80), Ok(0x80));
    assert_eq!(m(sc::SOUND_MIXER_READ_RECSRC, 0), Ok(0x800));
    assert_eq!(m(sc::SOUND_MIXER_WRITE_MUTE, 0x10), Ok(0x10));
    assert_eq!(m(sc::SOUND_MIXER_READ_ENHANCE, 0), Err(Errno::ENXIO));
}

#[test]
fn the_directions_cycle_on_their_own_clocks() {
    let p = device();
    let (d, _) = open(&p, true, true);
    let data = alloc::vec![0x10u8; 4096];
    assert_eq!(d.write(&data), Ok(data.len()));
    // The first read starts capture.
    let mut first = [0u8; 16];
    assert_eq!(d.read(&mut first), Ok(0));
    // Capture advances without taking playback's frames, and playback without capture's.
    let input = alloc::vec![256i32; 480 * 2];
    assert_eq!(p.cycle_rec(480, Some(&input)), 480);
    assert!(!d.drained(), "playback did not run on a capture cycle");
    let mut out = alloc::vec![0i32; 480 * 2];
    assert_eq!(p.cycle_play(480, &mut out), 480);
    assert!(out.iter().any(|&s| s != 0));
    let mut big = alloc::vec![0u8; 8192];
    assert_eq!(d.read(&mut big), Ok(480 * 4));
}

#[test]
fn levels_start_where_the_driver_says_and_changes_reach_it() {
    use core::sync::atomic::AtomicI32;
    struct Seen(AtomicI32, AtomicU32);
    impl crate::pcm::MixerHook for Seen {
        fn level(&self, dev: usize, left: u8, right: u8) {
            self.0.store(
                dev as i32 * 10_000 + i32::from(left) * 100 + i32::from(right),
                Ordering::Relaxed,
            );
        }
        fn mute(&self, mask: u32) {
            self.1.store(mask, Ordering::Relaxed);
        }
        fn recsrc(&self, _: u32) {}
    }
    let p = device();
    p.set_levels(&[(0, 40, 40)]);
    let m = |req: u32, v: i32| {
        let mut a = v.to_ne_bytes();
        ioctl::mixer_node(&p, req, &mut a).map(|()| u32::from_ne_bytes(a))
    };
    assert_eq!(m(sc::mixer_read(sc::SOUND_MIXER_VOLUME), 0), Ok(0x2828));
    let seen = Arc::new(Seen(AtomicI32::new(-1), AtomicU32::new(0)));
    p.set_mixer_hook(seen.clone());
    assert_eq!(
        m(sc::mixer_write(sc::SOUND_MIXER_VOLUME), 0x3020),
        Ok(0x3020)
    );
    assert_eq!(seen.0.load(Ordering::Relaxed), 3248);
    assert_eq!(m(sc::SOUND_MIXER_WRITE_MUTE, 0x10), Ok(0x10));
    assert_eq!(seen.1.load(Ordering::Relaxed), 0x10);
}
