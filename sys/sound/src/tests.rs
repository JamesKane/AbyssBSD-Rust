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

// ---------------------------------------------------------------------------------------------
// The native face's streams

mod native {
    use super::*;
    use crate::native::{self, Kind, Spec, Target, page};
    use crate::registry;
    use crate::ring::VecMemory;

    /// The registry is the process's: one test at a time uses it.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn one() -> std::sync::MutexGuard<'static, ()> {
        ONE.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn dev(unit: u32) -> Arc<Pcm> {
        let mut c = device();
        // `device()` is unit 0: remake it with the unit asked.
        drop(core::mem::replace(&mut c, device()));
        let p = Pcm::new(PcmConfig {
            unit,
            ..config_of(&c)
        });
        // The device's `pcm` level at 100 percent is unity gain: the tests' arithmetic is exact.
        p.set_levels(&[(4, 100, 100)]);
        p
    }

    fn config_of(p: &Arc<Pcm>) -> PcmConfig {
        let c = p.config();
        PcmConfig {
            unit: c.unit,
            desc: c.desc.clone(),
            status: c.status.clone(),
            hw: c.hw,
            mixer: c.mixer,
            mix_format: c.mix_format,
            mix_rate: c.mix_rate,
            alias: None,
            attach_info: String::new(),
            hw_buffer: c.hw_buffer,
        }
    }

    fn spec(kind: Kind, target: Target) -> Spec {
        Spec {
            kind,
            target,
            format: Format::new(SampleFormat::S16Le, 2),
            rate: 48000,
            ring_frames: 1024,
            period_frames: 256,
        }
    }

    fn make(kind: Kind, target: Target) -> (Arc<native::Stream>, Arc<Count>) {
        let sp = spec(kind, target);
        let w = Arc::new(Count(AtomicU32::new(0)));
        let s = native::create(sp, VecMemory::new(sp.block_bytes()), w.clone(), 0).unwrap();
        (s, w)
    }

    fn word(s: &native::Stream, at: usize) -> u64 {
        let mut b = [0u8; 8];
        s.memory().read_at(at, &mut b);
        u64::from_le_bytes(b)
    }

    /// Writes `n` frames whose left sample is `first + i` and right is its negative, as a program
    /// does: into the ring, then its position.
    fn write_frames(s: &native::Stream, at: u64, first: i16, n: usize) {
        for i in 0..n {
            let l = first.wrapping_add(i as i16);
            let mut f = [0u8; 4];
            f[..2].copy_from_slice(&l.to_le_bytes());
            f[2..].copy_from_slice(&(-l).to_le_bytes());
            let slot = ((at + i as u64) % 1024) as usize;
            s.memory().write_at(native::RING_OFFSET + slot * 4, &f);
        }
        s.memory()
            .write_at(native::CLIENT_PAGE, &(at + n as u64).to_le_bytes());
    }

    fn cycle(p: &Arc<Pcm>, frames: usize) -> alloc::vec::Vec<i32> {
        let mut out = alloc::vec![0i32; frames * 2];
        assert_eq!(p.cycle(frames, &mut out, None), frames);
        out
    }

    #[test]
    fn a_stream_plays_what_the_program_wrote_and_publishes_its_position() {
        let _g = one();
        let p = dev(70);
        registry::insert(&p);
        let (s, woke) = make(Kind::Play, Target::Unit(70));
        write_frames(&s, 0, 100, 300);
        s.start();
        let out = cycle(&p, 256);
        assert_eq!((out[0], out[1]), (100 << 16, -100 << 16));
        assert_eq!((out[2 * 255], out[2 * 255 + 1]), (355 << 16, -355 << 16));
        assert_eq!(word(&s, page::POSITION), 256);
        assert_eq!(word(&s, page::DEVICE_FRAMES), 256);
        assert_eq!(word(&s, page::UNIT), 70);
        assert_eq!(
            word(&s, page::SEQ) & 1,
            0,
            "the sequence count is even between writes"
        );
        assert!(woke.0.load(Ordering::Relaxed) >= 1, "one wake a cycle");
        // 44 frames are left: the next cycle plays them, then silence, and counts the underrun.
        let out = cycle(&p, 256);
        assert_eq!(out[2 * 43], 399 << 16);
        assert_eq!(out[2 * 44], 0);
        assert_eq!(s.counts().0, 1);
        assert_eq!(word(&s, page::UNDERRUNS), 1);
        s.close();
        registry::take(&p);
    }

    #[test]
    fn a_lying_position_is_clamped() {
        let _g = one();
        let p = dev(71);
        registry::insert(&p);
        let (s, _) = make(Kind::Play, Target::Unit(71));
        write_frames(&s, 0, 1, 16);
        // The program says it has written a million frames more than the ring holds.
        s.memory()
            .write_at(native::CLIENT_PAGE, &5_000_000u64.to_le_bytes());
        s.start();
        let _ = cycle(&p, 64);
        assert_eq!(s.counts().1, 1, "an overrun, not a read past the ring");
        assert_eq!(word(&s, page::POSITION), 5_000_000 - 1024 + 64);
        s.close();
        registry::take(&p);
    }

    #[test]
    fn the_gain_is_the_streams_and_another_party_can_set_it() {
        let _g = one();
        let p = dev(72);
        registry::insert(&p);
        let (s, _) = make(Kind::Play, Target::Unit(72));
        write_frames(&s, 0, 1000, 512);
        s.start();
        let full = cycle(&p, 8)[0];
        // The mixer's `pcm` level is part of the product: remember what 100 percent gives.
        native::find(s.id()).unwrap().set_gain(50, 25, false);
        let out = cycle(&p, 8);
        assert!(
            out[0] < full && out[1].abs() < out[0],
            "left half, right a quarter"
        );
        native::find(s.id()).unwrap().set_gain(100, 100, true);
        assert_eq!(cycle(&p, 8)[0], 0);
        assert_eq!(word(&s, page::GAIN), 0);
        s.close();
        registry::take(&p);
    }

    #[test]
    fn a_move_continues_from_the_next_sample() {
        let _g = one();
        let (a, b) = (dev(73), dev(74));
        registry::insert(&a);
        registry::insert(&b);
        let (s, _) = make(Kind::Play, Target::Unit(73));
        write_frames(&s, 0, 10, 512);
        s.start();
        let first = cycle(&a, 100);
        assert_eq!(first[2 * 99], 109 << 16);
        s.move_target(Target::Unit(74)).unwrap();
        assert!(
            cycle(&a, 100).iter().all(|v| *v == 0),
            "nothing on the old device"
        );
        let second = cycle(&b, 100);
        assert_eq!(second[0], 110 << 16, "the next sample, on the new device");
        assert_eq!(word(&s, page::UNIT), 74);
        assert_eq!(s.move_target(Target::Unit(99)), Err(Errno::ENODEV));
        s.close();
        registry::take(&a);
        registry::take(&b);
    }

    #[test]
    fn a_detaching_device_moves_its_streams_and_with_none_left_they_wait() {
        let _g = one();
        let (a, b) = (dev(75), dev(76));
        registry::insert(&a);
        registry::insert(&b);
        let (s, _) = make(Kind::Play, Target::Unit(75));
        write_frames(&s, 0, 10, 512);
        s.start();
        assert_eq!(cycle(&a, 10)[0], 10 << 16);
        registry::take(&a);
        native::device_removed(&a);
        assert_eq!(s.device().map(|p| p.config().unit), Some(76));
        assert_eq!(cycle(&b, 10)[0], 20 << 16);
        registry::take(&b);
        native::device_removed(&b);
        assert!(s.device().is_none());
        assert_eq!(word(&s, page::STATE), 2, "orphaned");
        assert_eq!(word(&s, page::UNIT), u64::MAX);
        // A device comes back: the stream goes on from where it was.
        let c = dev(75);
        registry::insert(&c);
        native::device_added(&c);
        assert_eq!(cycle(&c, 10)[0], 30 << 16);
        s.close();
        registry::take(&c);
    }

    #[test]
    fn a_tap_equals_the_mix() {
        let _g = one();
        let p = dev(77);
        registry::insert(&p);
        let (play, _) = make(Kind::Play, Target::Unit(77));
        let (other, _) = make(Kind::Play, Target::Unit(77));
        let (tap, _) = make(Kind::Tap, Target::Unit(77));
        write_frames(&play, 0, 500, 256);
        write_frames(&other, 0, -300, 256);
        play.set_gain(80, 80, false);
        play.start();
        other.start();
        tap.start();
        let out = cycle(&p, 128);
        // The tap holds the frames the device was handed, as s16, byte for byte.
        let mut want = alloc::vec![0u8; 128 * 4];
        assert_eq!(p.encode_mix(&out, &mut want), 256);
        let mut got = alloc::vec![0u8; 128 * 4];
        tap.memory().read_at(native::RING_OFFSET, &mut got);
        assert_eq!(got, want);
        assert_eq!(tap.position(), 128);
        play.close();
        other.close();
        tap.close();
        registry::take(&p);
    }

    #[test]
    fn capture_fills_the_ring_from_the_input() {
        let _g = one();
        let p = dev(78);
        registry::insert(&p);
        let (cap, _) = make(Kind::Capture, Target::Unit(78));
        cap.start();
        let input: alloc::vec::Vec<i32> = (0..64).map(|i| (i + 1) << 16).collect();
        let mut out = alloc::vec![0i32; 64];
        p.cycle(32, &mut out, Some(&input));
        let mut b = [0u8; 2];
        cap.memory().read_at(native::RING_OFFSET + 2 * 2, &mut b);
        assert_eq!(i16::from_le_bytes(b), 3);
        assert_eq!(cap.position(), 32);
        assert_eq!(p.wants(), (true, false));
        cap.close();
        registry::take(&p);
    }

    #[test]
    fn a_default_stream_follows_the_default_unit() {
        let _g = one();
        let (a, b) = (dev(80), dev(81));
        registry::insert(&a);
        registry::insert(&b);
        registry::set_default_unit(80).unwrap();
        let (s, _) = make(Kind::Play, Target::Default);
        assert_eq!(s.device().map(|p| p.config().unit), Some(80));
        registry::set_default_unit(81).unwrap();
        assert_eq!(s.device().map(|p| p.config().unit), Some(81));
        s.close();
        registry::take(&a);
        registry::take(&b);
        registry::set_default_unit(0).ok();
    }
}
