// SPDX-License-Identifier: BSD-2-Clause
//! One open of a `/dev/dsp` node: a playback channel, a capture channel, or both, with the
//! settings and buffers `sound(4)` keeps for each.
//!
//! Behavior reference: sys/dev/sound/pcm/{dsp.c,channel.c,buffer.c}; the recorded results in
//! tests/corpus/freebsd/sound/ are the specification.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use abi::errno::Errno;
use pcm::format::{Format, SampleFormat, decode, encode};
use pcm::mix::mix_into;
use pcm::pipeline::Converter;
use pcm::volume::{self, Gain};
use sync::SpinLock;

use crate::pcm::{MAX_BUFFER, Pcm, PcmConfig, Waker};
use crate::ring::Ring;

/// Bytes a channel peeks from its ring at a time.
const CHUNK: usize = 16384;
/// `vpc` level that is 0 dB (`hw.snd.vpc_0db`).
pub const VPC_0DB: u8 = 45;

/// Which way a channel goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Play,
    Rec,
}

/// A channel's settings and buffer.
pub struct Chan {
    pub dir: Dir,
    pub fmt: SampleFormat,
    pub channels: u8,
    pub rate: u32,
    pub blksz: usize,
    pub blkcnt: usize,
    /// `SNDCTL_DSP_SETFRAGMENT` or `SETBLKSIZE` chose the geometry.
    pub frag_set: bool,
    pub ring: Ring,
    conv: Option<Converter>,
    /// Moving samples now.
    pub running: bool,
    /// A program wrote the trigger, so writes and reads no longer start the channel.
    pub user_trigger: bool,
    /// Data has flowed since the last reset: the format can no longer change.
    pub started: bool,
    pub mapped: bool,
    /// `vpc` volume, left and right (45 is 0 dB).
    pub volume: (u8, u8),
    pub underruns: u32,
    pub overruns: u32,
    pub lasterror: i32,
    sweep_frac: u64,
    buf: Vec<u8>,
}

impl Chan {
    fn new(pcm: &Pcm, dir: Dir) -> Self {
        let mem = pcm.alloc_memory(MAX_BUFFER);
        let mut c = Self {
            dir,
            fmt: SampleFormat::S16Le,
            channels: 2,
            rate: pcm.cfg.mix_rate,
            blksz: 0,
            blkcnt: 0,
            frag_set: false,
            ring: Ring::new(mem, MAX_BUFFER),
            conv: None,
            running: false,
            user_trigger: false,
            started: false,
            mapped: false,
            volume: (VPC_0DB, VPC_0DB),
            underruns: 0,
            overruns: 0,
            lasterror: 0,
            sweep_frac: 0,
            buf: alloc::vec![0; CHUNK],
        };
        let lat = pcm.settings.lock().latency;
        c.set_policy(lat);
        c.rebuild(&pcm.cfg);
        c
    }

    /// Bytes in one frame in the program's format.
    #[must_use]
    pub fn frame_bytes(&self) -> usize {
        Format::new(self.fmt, self.channels).frame_bytes()
    }

    /// The converter between the program's format and the device's mix.
    fn rebuild(&mut self, cfg: &PcmConfig) {
        let user = Format::new(self.fmt, self.channels);
        self.conv = match self.dir {
            Dir::Play => Converter::new(user, self.rate, cfg.mix_format, cfg.mix_rate),
            Dir::Rec => Converter::new(cfg.mix_format, cfg.mix_rate, user, self.rate),
        };
    }

    /// `SNDCTL_DSP_POLICY`: a block of `256 << policy` bytes, the buffer 8 blocks or, for big
    /// blocks, two, up to the most a buffer holds.
    pub fn set_policy(&mut self, policy: u8) {
        let fb = self.frame_bytes();
        let want = (256usize << policy.min(10)).min(MAX_BUFFER / 2);
        let blksz = (want / fb).max(1) * fb;
        let total = (blksz * 2).clamp(8192, MAX_BUFFER);
        self.set_geometry(blksz, (total / blksz).max(2));
    }

    /// Chooses the block size and count (clamped to what a buffer holds); the contents go.
    pub fn set_geometry(&mut self, blksz: usize, blkcnt: usize) {
        let fb = self.frame_bytes();
        let blksz = (blksz.clamp(fb.max(16), MAX_BUFFER) / fb.max(1)).max(1) * fb.max(1);
        let blkcnt = blkcnt.clamp(2, (MAX_BUFFER / blksz).max(2)).min(8192);
        self.blksz = blksz;
        self.blkcnt = blkcnt;
        self.ring.resize(blksz * blkcnt);
    }

    /// Bytes a program can write now (playback) or read now (capture).
    #[must_use]
    pub fn ready(&self) -> usize {
        match self.dir {
            Dir::Play => self.ring.free(),
            Dir::Rec => self.ring.used(),
        }
    }

    fn reset(&mut self) {
        self.running = false;
        self.started = false;
        self.user_trigger = false;
        self.ring.clear();
        self.sweep_frac = 0;
    }
}

opaque_debug!(Chan, Dsp, DspState);

/// An open `/dev/dsp`.
pub struct Dsp {
    pub(crate) pcm: Arc<Pcm>,
    pub(crate) st: SpinLock<DspState>,
    waker: Arc<dyn Waker>,
    wake_pending: AtomicBool,
}

/// Everything a program's requests change.
pub struct DspState {
    pub play: Option<Chan>,
    pub rec: Option<Chan>,
    pub nonblock: bool,
    pub closed: bool,
}

impl Dsp {
    pub(crate) fn new(pcm: Arc<Pcm>, read: bool, write: bool, waker: Arc<dyn Waker>) -> Arc<Self> {
        let play = write.then(|| Chan::new(&pcm, Dir::Play));
        let rec = read.then(|| Chan::new(&pcm, Dir::Rec));
        Arc::new(Self {
            pcm,
            st: SpinLock::new(DspState {
                play,
                rec,
                nonblock: false,
                closed: false,
            }),
            waker,
            wake_pending: AtomicBool::new(false),
        })
    }

    /// The device.
    #[must_use]
    pub fn pcm(&self) -> &Arc<Pcm> {
        &self.pcm
    }

    /// Ends the open: the channels stop, and the device forgets them. The memory a program mapped
    /// stays valid until it unmaps it.
    pub fn close(self: &Arc<Self>) {
        {
            let mut st = self.st.lock();
            st.closed = true;
            if let Some(c) = st.play.as_mut() {
                c.reset();
            }
            if let Some(c) = st.rec.as_mut() {
                c.reset();
            }
        }
        self.pcm.forget(self);
    }

    /// Wakes whoever waits on the channels, if the cycle said so.
    pub(crate) fn wake_if_pending(&self) {
        if self.wake_pending.swap(false, Ordering::AcqRel) {
            self.waker.wake();
        }
    }

    fn wake_later(&self) {
        self.wake_pending.store(true, Ordering::Release);
    }

    /// Wakes now, from a request rather than the cycle.
    pub(crate) fn wake(&self) {
        self.waker.wake();
    }

    /// The cycle's playback half: takes `frames` mix frames from the channel into `out`.
    pub(crate) fn pull(
        &self,
        frames: usize,
        pcm_gain: Gain,
        cfg: &PcmConfig,
        mixed: &mut [i32],
        bytes: &mut [u8],
        out: &mut [i32],
    ) {
        let mut st = self.st.lock();
        let Some(c) = st.play.as_mut() else { return };
        if !c.running {
            return;
        }
        let mch = usize::from(cfg.mix_format.channels);
        let mfb = cfg.mix_format.frame_bytes();
        let Some(mut conv) = c.conv.take() else {
            return;
        };
        let mut made = 0usize;
        if c.mapped {
            c.sweep_frac += frames as u64 * u64::from(c.rate);
            let src_frames = (c.sweep_frac / u64::from(cfg.mix_rate)) as usize;
            c.sweep_frac %= u64::from(cfg.mix_rate);
            let fb = c.frame_bytes();
            let mut left = src_frames * fb;
            while left > 0 && made < frames {
                let n = left.min(CHUNK).min(c.ring.size());
                let n = n / fb * fb;
                if n == 0 {
                    break;
                }
                c.ring.sweep(&mut c.buf[..n]);
                let (_, p) = conv.convert(&c.buf[..n], &mut bytes[made * mfb..frames * mfb]);
                made += p / mfb;
                left -= n;
            }
        } else {
            while made < frames {
                let n = c.ring.peek(&mut c.buf);
                if n == 0 {
                    break;
                }
                let (used, p) = conv.convert(&c.buf[..n], &mut bytes[made * mfb..frames * mfb]);
                c.ring.advance(used);
                made += p / mfb;
                if used == 0 && p == 0 {
                    break;
                }
            }
            if made < frames && c.started && c.ring.used() < c.frame_bytes() {
                c.underruns = c.underruns.wrapping_add(1);
            }
        }
        c.conv = Some(conv);
        if made > 0 {
            let got = decode(
                cfg.mix_format.sample,
                &bytes[..made * mfb],
                &mut mixed[..made * mch],
            );
            let n = got / mch.max(1);
            let g = |v: u8| {
                Gain::from_percent(((u32::from(v) * 100) / u32::from(VPC_0DB)).min(100) as u8)
            };
            let (l, r) = (g(c.volume.0), g(c.volume.1));
            let scale = |gain: Gain, base: Gain| {
                Gain::from_q16(((u64::from(gain.q16()) * u64::from(base.q16())) >> 16) as u32)
            };
            volume::apply(
                &mut mixed[..n * mch],
                cfg.mix_format.channels,
                scale(l, pcm_gain),
                scale(r, pcm_gain),
            );
            mix_into(&mut out[..n * mch], &mixed[..n * mch]);
        }
        if c.ring.free() >= c.blksz {
            self.wake_later();
        }
    }

    /// The cycle's capture half: gives the channel `frames` mix frames.
    pub(crate) fn push(
        &self,
        frames: usize,
        cfg: &PcmConfig,
        input: Option<&[i32]>,
        mixed: &mut [i32],
        bytes: &mut [u8],
    ) {
        let mut st = self.st.lock();
        let Some(c) = st.rec.as_mut() else { return };
        if !c.running {
            return;
        }
        let mch = usize::from(cfg.mix_format.channels);
        let mfb = cfg.mix_format.frame_bytes();
        let Some(mut conv) = c.conv.take() else {
            return;
        };
        let src: &[i32] = match input {
            Some(i) => &i[..(frames * mch).min(i.len())],
            None => {
                mixed[..frames * mch].fill(0);
                &mixed[..frames * mch]
            }
        };
        // `encode` counts samples; the converter wants bytes.
        let n = encode(cfg.mix_format.sample, src, &mut bytes[..frames * mfb])
            * cfg.mix_format.sample.bytes_per_sample();
        let mut at = 0usize;
        while at < n {
            let (used, p) = conv.convert(&bytes[at..n], &mut c.buf);
            if used == 0 && p == 0 {
                break;
            }
            at += used;
            if c.mapped {
                c.ring.fill(&c.buf[..p]);
            } else {
                let pushed = c.ring.push(&c.buf[..p]);
                if pushed < p {
                    c.overruns = c.overruns.wrapping_add(1);
                }
            }
        }
        c.conv = Some(conv);
        if c.ring.used() >= c.blksz {
            self.wake_later();
        }
    }

    /// `write(2)`: queues as much of `data` as fits and returns how much; 0 when full (the caller
    /// waits and tries again).
    ///
    /// # Errors
    ///
    /// `EBADF` without a playback channel; `EINVAL` while the buffer is mapped.
    pub fn write(&self, data: &[u8]) -> Result<usize, Errno> {
        let mut st = self.st.lock();
        let c = st.play.as_mut().ok_or(Errno::EBADF)?;
        if c.mapped {
            return Err(Errno::EINVAL);
        }
        let n = c.ring.push(data);
        if n > 0 {
            c.started = true;
            if !c.user_trigger {
                c.running = true;
            }
        }
        Ok(n)
    }

    /// `read(2)`: takes what the capture channel holds, up to `out.len()`; starts it on the first
    /// call. 0 when nothing waits.
    ///
    /// # Errors
    ///
    /// `EBADF` without a capture channel; `EINVAL` while the buffer is mapped.
    pub fn read(&self, out: &mut [u8]) -> Result<usize, Errno> {
        let mut st = self.st.lock();
        let c = st.rec.as_mut().ok_or(Errno::EBADF)?;
        if c.mapped {
            return Err(Errno::EINVAL);
        }
        if !c.running && !c.user_trigger {
            c.running = true;
            c.started = true;
        }
        Ok(c.ring.pop(out))
    }

    /// Whether `write` would take at least a block: `poll`'s `POLLOUT`. Starts a stopped channel
    /// that holds data, as the wait for room does.
    #[must_use]
    pub fn writable(&self) -> bool {
        self.writable_bytes().is_some()
    }

    /// [`Self::writable`], with the room the play ring has (what `EVFILT_WRITE` reports).
    pub fn writable_bytes(&self) -> Option<usize> {
        let mut st = self.st.lock();
        let c = st.play.as_mut()?;
        // Waiting for room starts a stopped channel that holds data, even one the program
        // stopped with a trigger (the recorded flow: a poll after `SETTRIGGER 0` and a write).
        if !c.running && !c.mapped && c.ring.used() > 0 {
            c.user_trigger = false;
            c.running = true;
            c.started = true;
        }
        (c.ring.free() >= c.blksz.min(c.ring.size())).then(|| c.ring.free())
    }

    /// Whether `read` would give at least a block: `poll`'s `POLLIN`. Starts capture.
    #[must_use]
    pub fn readable(&self) -> bool {
        self.readable_bytes().is_some()
    }

    /// [`Self::readable`], with the bytes the record ring holds (what `EVFILT_READ` reports).
    pub fn readable_bytes(&self) -> Option<usize> {
        let mut st = self.st.lock();
        let c = st.rec.as_mut()?;
        if !c.running && !c.user_trigger {
            c.running = true;
            c.started = true;
        }
        (c.ring.used() >= c.blksz.min(c.ring.size())).then(|| c.ring.used())
    }

    /// Nothing queued for playback: `SNDCTL_DSP_SYNC` is done waiting.
    #[must_use]
    pub fn drained(&self) -> bool {
        let st = self.st.lock();
        st.play
            .as_ref()
            .is_none_or(|c| c.ring.used() < c.frame_bytes() || !c.running)
    }

    /// Starts playback of what is queued (`SYNC` and `POST`), unless the program disabled it.
    pub fn kick(&self) {
        let mut st = self.st.lock();
        if let Some(c) = st.play.as_mut()
            && c.ring.used() > 0
            && !c.mapped
        {
            c.user_trigger = false;
            c.running = true;
            c.started = true;
        }
    }

    /// `SNDCTL_DSP_SYNC` finished: the channel is idle and may be reconfigured.
    pub fn sync_done(&self) {
        let mut st = self.st.lock();
        if let Some(c) = st.play.as_mut() {
            c.started = false;
            c.running = false;
            c.ring.clear();
        }
    }

    /// `SNDCTL_DSP_HALT` and its variants: stops and empties the channels asked.
    pub fn halt(&self, play: bool, rec: bool) {
        let mut st = self.st.lock();
        if play && let Some(c) = st.play.as_mut() {
            c.reset();
        }
        if rec && let Some(c) = st.rec.as_mut() {
            c.reset();
        }
    }

    /// How many directions the open has: 1 for playback or capture only, 2 for both.
    #[must_use]
    pub fn directions(&self) -> usize {
        let st = self.st.lock();
        usize::from(st.play.is_some()) + usize::from(st.rec.is_some())
    }

    /// Which directions the open has: `(capture, playback)`.
    #[must_use]
    pub fn open_for(&self) -> (bool, bool) {
        let st = self.st.lock();
        (st.rec.is_some(), st.play.is_some())
    }

    /// Sets `O_NONBLOCK`'s copy.
    pub fn set_nonblock(&self, on: bool) {
        self.st.lock().nonblock = on;
    }

    /// Whether `O_NONBLOCK` is set.
    #[must_use]
    pub fn nonblock(&self) -> bool {
        self.st.lock().nonblock
    }

    /// The memory of a channel's buffer for `mmap` of `bytes` bytes, and its size; the playback
    /// channel when there is one, else the capture channel. Marks the channel mapped.
    ///
    /// # Errors
    ///
    /// `EINVAL` without a channel, or for more bytes than the buffer holds.
    pub fn map(&self, bytes: usize) -> Result<(Arc<dyn crate::ring::Memory>, usize), Errno> {
        let mut st = self.st.lock();
        let c = if st.play.is_some() {
            st.play.as_mut()
        } else {
            st.rec.as_mut()
        }
        .ok_or(Errno::EINVAL)?;
        if bytes > c.ring.size() {
            return Err(Errno::EINVAL);
        }
        c.mapped = true;
        Ok((Arc::clone(c.ring.memory()), c.ring.size()))
    }

    /// The channel's settings changed: rebuild its converter.
    pub(crate) fn rebuilt(c: &mut Chan, cfg: &PcmConfig) {
        c.rebuild(cfg);
    }
}
