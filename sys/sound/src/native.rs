// SPDX-License-Identifier: BSD-2-Clause
//! The native face's streams (docs/AUDIO.md §4.4, §6): a program's buffer of samples that it
//! shares with the engine, played into (or captured from) a device, and moved between devices
//! while it runs.
//!
//! A stream is one block of memory the program maps: the **stream page** the engine writes (the
//! device clock, the engine's position, the next cycle's deadline, the counts of underruns), the
//! **client page** the program writes (its position), and the **ring** of frames. Neither side
//! trusts the other's page: the engine keeps its own copies of everything it decides by, reads
//! the program's position once a cycle and clamps it, and writes its page under a sequence count
//! the program can retry on. After one wait per cycle, a program needs no system call.
//!
//! A *tap* is a capture stream on a device's mix: what the device is about to play, after every
//! stream's gain and the device's `pcm` level.
//!
//! Behavior reference for the clock and the buffers: sys/dev/sound/pcm/{channel.c,buffer.c}; the
//! design is docs/AUDIO.md's own.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use abi::errno::Errno;
pub use pcm::format::{Format, SampleFormat};
use pcm::format::{decode, encode};
use pcm::mix::mix_into;
use pcm::pipeline::Converter;
use pcm::volume::{self, Gain};
use sync::{Once, SpinLock};

use crate::pcm::{Pcm, PcmConfig, Waker};
use crate::registry;
use crate::ring::Memory;

/// A page.
pub const PAGE: usize = 4096;
/// Where the program's page is in the block.
pub const CLIENT_PAGE: usize = PAGE;
/// Where the ring starts in the block.
pub const RING_OFFSET: usize = 2 * PAGE;
/// The most frames a ring holds.
pub const MAX_RING_FRAMES: usize = 1 << 20;
/// The stream page's magic: "AbySnd01".
pub const MAGIC: u64 = 0x3130_646e_5379_6241;

/// Offsets of the words in the stream page, each a `u64` the engine writes. Read `SEQ` before and
/// after the others: an odd value, or a change, means the engine was writing; read again.
pub mod page {
    pub const SEQ: usize = 0;
    pub const MAGIC: usize = 8;
    /// 0 stopped, 1 running, 2 orphaned (no device to play on).
    pub const STATE: usize = 16;
    /// Frames the engine has taken from the ring (playback) or put in it (capture).
    pub const POSITION: usize = 24;
    /// The device's frames moved since it started, and the time (nanoseconds, the kernel's
    /// monotonic clock) of the cycle that moved them.
    pub const DEVICE_FRAMES: usize = 32;
    pub const DEVICE_TIME: usize = 40;
    /// When the next cycle should run, in the same clock.
    pub const DEADLINE: usize = 48;
    pub const PERIOD_FRAMES: usize = 56;
    pub const RING_FRAMES: usize = 64;
    pub const UNDERRUNS: usize = 72;
    pub const OVERRUNS: usize = 80;
    /// The device's unit, or all ones when orphaned.
    pub const UNIT: usize = 88;
    /// Frames between the program's write and the sound leaving the device, or the reverse for
    /// capture, at the last cycle.
    pub const LATENCY: usize = 96;
    pub const RATE: usize = 104;
    /// Cycles that touched the stream.
    pub const CYCLES: usize = 112;
    /// Left and right gain in percent, left in the low byte.
    pub const GAIN: usize = 120;
}

/// What a stream does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The program's samples play on the device.
    Play,
    /// The device's input is the program's.
    Capture,
    /// The device's mix is the program's.
    Tap,
}

/// Which device a stream runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Whatever `hw.snd.default_unit` is, now and after it changes.
    Default,
    Unit(u32),
}

/// What a program asks for.
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub kind: Kind,
    pub target: Target,
    pub format: Format,
    pub rate: u32,
    pub ring_frames: usize,
    pub period_frames: usize,
}

impl Spec {
    /// The block's size in bytes for this spec.
    #[must_use]
    pub fn block_bytes(&self) -> usize {
        let ring = self.ring_frames * self.format.frame_bytes();
        RING_OFFSET + ring.div_ceil(PAGE) * PAGE
    }

    fn check(&self) -> Result<(), Errno> {
        if self.rate == 0
            || self.rate > 2_016_000
            || self.format.channels == 0
            || self.ring_frames < 2
            || self.ring_frames > MAX_RING_FRAMES
            || self.period_frames == 0
            || self.period_frames > self.ring_frames
        {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }
}

/// Where the engine reads the kernel's clock.
static CLOCK: Once<fn() -> u64> = Once::new();

/// Installs the clock the stream pages are stamped with, once.
pub fn set_clock(f: fn() -> u64) {
    let _ = CLOCK.set(f);
}

fn now() -> u64 {
    CLOCK.get().map_or(0, |f| f())
}

/// Bytes the converter works through at a time.
const CHUNK: usize = 8192;

/// What changes while a stream runs.
struct State {
    /// Where it plays now; `None` when orphaned.
    route: Option<Arc<Pcm>>,
    target: Target,
    running: bool,
    /// The engine's position in frames, never reset.
    pos: u64,
    conv: Option<Converter>,
    gain: (u8, u8),
    mute: bool,
    underruns: u64,
    overruns: u64,
    cycles: u64,
    /// The device's frames moved while this stream was on it.
    device_frames: u64,
    buf: Vec<u8>,
    closed: bool,
}

/// One stream.
pub struct Stream {
    id: u64,
    owner: u64,
    spec: Spec,
    mem: Arc<dyn Memory>,
    waker: Arc<dyn Waker>,
    wake_pending: AtomicBool,
    st: SpinLock<State>,
}

opaque_debug!(Stream);

static STREAMS: SpinLock<Vec<Arc<Stream>>> = SpinLock::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Makes a stream on the device `spec.target` names, in `mem`, which holds
/// [`Spec::block_bytes`] bytes and starts zeroed.
///
/// # Errors
///
/// `EINVAL` for a spec the engine cannot serve or memory too small, `ENODEV` when the target
/// names a device that is not there.
pub fn create(
    spec: Spec,
    mem: Arc<dyn Memory>,
    waker: Arc<dyn Waker>,
    owner: u64,
) -> Result<Arc<Stream>, Errno> {
    spec.check()?;
    if mem.len() < spec.block_bytes() {
        return Err(Errno::EINVAL);
    }
    let route = match spec.target {
        Target::Unit(u) => Some(registry::unit(u).ok_or(Errno::ENODEV)?),
        Target::Default => default_device(None),
    };
    let s = Arc::new(Stream {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        owner,
        spec,
        mem,
        waker,
        wake_pending: AtomicBool::new(false),
        st: SpinLock::new(State {
            route: None,
            target: spec.target,
            running: false,
            pos: 0,
            conv: None,
            gain: (100, 100),
            mute: false,
            underruns: 0,
            overruns: 0,
            cycles: 0,
            device_frames: 0,
            buf: alloc::vec![0; CHUNK],
            closed: false,
        }),
    });
    s.mem.write_at(page::MAGIC, &MAGIC.to_le_bytes());
    STREAMS.lock().push(Arc::clone(&s));
    s.move_to(route);
    Ok(s)
}

/// Every stream, by identity.
#[must_use]
pub fn all() -> Vec<Arc<Stream>> {
    STREAMS.lock().clone()
}

/// The stream with identity `id`.
#[must_use]
pub fn find(id: u64) -> Option<Arc<Stream>> {
    STREAMS.lock().iter().find(|s| s.id == id).cloned()
}

/// The device a default stream plays on: the default unit's, or else the first that is not
/// `except`.
fn default_device(except: Option<&Arc<Pcm>>) -> Option<Arc<Pcm>> {
    let all = registry::all();
    let ok = |p: &&Arc<Pcm>| except.is_none_or(|e| !Arc::ptr_eq(e, p));
    u32::try_from(registry::default_unit())
        .ok()
        .and_then(|u| all.iter().filter(ok).find(|p| p.config().unit == u))
        .or_else(|| all.iter().find(ok))
        .cloned()
}

/// A device came: streams with nowhere to play go to it.
pub fn device_added(p: &Arc<Pcm>) {
    let adopt: Vec<Arc<Stream>> = all()
        .into_iter()
        .filter(|s| {
            let st = s.st.lock();
            st.route.is_none()
                && !st.closed
                && match st.target {
                    Target::Default => true,
                    Target::Unit(u) => u == p.config().unit,
                }
        })
        .collect();
    Stream::move_all(&adopt, Some(p));
}

/// A device is going: its streams move to the default device, or to any other, and with none
/// left they wait, silent, for one to come.
pub fn device_removed(p: &Arc<Pcm>) {
    let here: Vec<Arc<Stream>> = all()
        .into_iter()
        .filter(|s| {
            s.st.lock()
                .route
                .as_ref()
                .is_some_and(|r| Arc::ptr_eq(r, p))
        })
        .collect();
    let to = default_device(Some(p));
    Stream::move_all(&here, to.as_ref());
}

/// `hw.snd.default_unit` changed: the streams that follow the default go to the new one.
pub fn default_changed() {
    for s in all() {
        let follows = {
            let st = s.st.lock();
            st.target == Target::Default && !st.closed
        };
        if follows {
            let to = default_device(None);
            s.move_to(to);
        }
    }
}

impl Stream {
    /// The stream's identity, stable while it moves.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Who made it: the jail's identity in the high half, the user in the low (the face's to
    /// decide what that allows).
    #[must_use]
    pub fn owner(&self) -> u64 {
        self.owner
    }

    /// What it was asked to be.
    #[must_use]
    pub fn spec(&self) -> &Spec {
        &self.spec
    }

    /// The block a program maps.
    #[must_use]
    pub fn memory(&self) -> &Arc<dyn Memory> {
        &self.mem
    }

    /// The device it plays on now.
    #[must_use]
    pub fn device(&self) -> Option<Arc<Pcm>> {
        self.st.lock().route.clone()
    }

    /// The device it was asked for: [`Target::Default`] while it follows the default.
    #[must_use]
    pub fn target(&self) -> Target {
        self.st.lock().target
    }

    /// Left and right gain in percent.
    #[must_use]
    pub fn gain(&self) -> (u8, u8) {
        self.st.lock().gain
    }

    /// Whether it is running.
    #[must_use]
    pub fn running(&self) -> bool {
        self.st.lock().running
    }

    /// Frames the engine has taken from the ring or put into it.
    #[must_use]
    pub fn position(&self) -> u64 {
        self.st.lock().pos
    }

    /// Frames the program should move now: the ring's room for playback, the frames waiting for
    /// capture and taps. Zero while stopped.
    #[must_use]
    pub fn service_frames(&self) -> usize {
        let st = self.st.lock();
        if !st.running {
            return 0;
        }
        let ring = self.spec.ring_frames as u64;
        let client = self.client_position();
        let n = match self.spec.kind {
            Kind::Play => ring.saturating_sub(client.saturating_sub(st.pos)),
            Kind::Capture | Kind::Tap => st.pos.saturating_sub(client).min(ring),
        };
        n as usize
    }

    /// Counts of underruns and overruns.
    #[must_use]
    pub fn counts(&self) -> (u64, u64) {
        let st = self.st.lock();
        (st.underruns, st.overruns)
    }

    /// Starts the stream.
    pub fn start(&self) {
        {
            let mut st = self.st.lock();
            st.running = true;
        }
        self.publish_now();
        self.waker.wake();
    }

    /// Stops it; the ring keeps what it holds.
    pub fn stop(&self) {
        self.st.lock().running = false;
        self.publish_now();
        self.waker.wake();
    }

    /// Whether everything the program wrote has been played (always, for capture).
    #[must_use]
    pub fn drained(&self) -> bool {
        if self.spec.kind != Kind::Play {
            return true;
        }
        let st = self.st.lock();
        !st.running || st.pos >= self.client_position()
    }

    /// Sets the gain in percent (0 to 100), and whether it is muted.
    pub fn set_gain(&self, left: u8, right: u8, mute: bool) {
        {
            let mut st = self.st.lock();
            st.gain = (left.min(100), right.min(100));
            st.mute = mute;
        }
        self.publish_now();
    }

    /// Moves the stream to `target`: another device, or the default (which it then follows).
    ///
    /// # Errors
    ///
    /// `ENODEV` when no such device exists.
    pub fn move_target(self: &Arc<Self>, target: Target) -> Result<(), Errno> {
        let to = match target {
            Target::Unit(u) => Some(registry::unit(u).ok_or(Errno::ENODEV)?),
            Target::Default => default_device(None),
        };
        self.st.lock().target = target;
        self.move_to(to);
        Ok(())
    }

    /// Ends the stream: it leaves its device and the list.
    pub fn close(self: &Arc<Self>) {
        self.st.lock().closed = true;
        self.move_to(None);
        STREAMS.lock().retain(|s| !Arc::ptr_eq(s, self));
    }

    /// Takes the stream off its device and puts it on `to`: the ring and the position stay, so
    /// the first cycle on the new device continues from the frame the old one stopped at.
    fn move_to(self: &Arc<Self>, to: Option<Arc<Pcm>>) {
        Self::move_all(core::slice::from_ref(self), to.as_ref());
    }

    /// Several streams to one device at once, so that no cycle of either device sees some of them
    /// and not the others (a tap and the stream it taps, leaving a device together).
    fn move_all(streams: &[Arc<Self>], to: Option<&Arc<Pcm>>) {
        // Off the old devices, each device's streams in one step. Not while holding a stream's
        // lock: a cycle takes the device's, then the stream's.
        let mut olds: Vec<(Arc<Pcm>, Vec<Arc<Self>>)> = Vec::new();
        for s in streams {
            if let Some(o) = s.st.lock().route.take() {
                match olds.iter_mut().find(|(p, _)| Arc::ptr_eq(p, &o)) {
                    Some((_, group)) => group.push(Arc::clone(s)),
                    None => olds.push((o, alloc::vec![Arc::clone(s)])),
                }
            }
        }
        for (o, group) in &olds {
            o.detach_natives(group);
        }
        for s in streams {
            let mut st = s.st.lock();
            st.conv = None;
            st.route = to.cloned();
            if let Some(p) = to {
                st.conv = s.converter(p.config());
            }
            // The new device counts its own frames.
            st.device_frames = 0;
        }
        if let Some(p) = to {
            p.attach_natives(streams);
        }
        for s in streams {
            s.publish_now();
            s.waker.wake();
        }
    }

    fn converter(&self, cfg: &PcmConfig) -> Option<Converter> {
        match self.spec.kind {
            Kind::Play => Converter::new(
                self.spec.format,
                self.spec.rate,
                cfg.mix_format,
                cfg.mix_rate,
            ),
            Kind::Capture | Kind::Tap => Converter::new(
                cfg.mix_format,
                cfg.mix_rate,
                self.spec.format,
                self.spec.rate,
            ),
        }
    }

    // -----------------------------------------------------------------------------------------
    // The memory

    fn word(&self, at: usize) -> u64 {
        let mut b = [0u8; 8];
        self.mem.read_at(at, &mut b);
        u64::from_le_bytes(b)
    }

    fn put(&self, at: usize, v: u64) {
        self.mem.write_at(at, &v.to_le_bytes());
    }

    /// The program's position, as it wrote it.
    fn client_position(&self) -> u64 {
        let v = self.word(CLIENT_PAGE);
        // What the program wrote before it published the position is read after it.
        core::sync::atomic::fence(Ordering::Acquire);
        v
    }

    /// Writes the stream page under its sequence count.
    fn publish(&self, st: &State, cfg: Option<&PcmConfig>, time: u64) {
        let seq = self.word(page::SEQ);
        self.put(page::SEQ, seq.wrapping_add(1) | 1);
        let running = st.running;
        let state = if st.route.is_none() {
            2
        } else {
            u64::from(running)
        };
        self.put(page::STATE, state);
        self.put(page::POSITION, st.pos);
        self.put(page::DEVICE_FRAMES, st.device_frames);
        self.put(page::DEVICE_TIME, time);
        if let Some(c) = cfg {
            let period = (self.spec.period_frames as u64 * u64::from(c.mix_rate))
                / u64::from(self.spec.rate.max(1));
            let ns = period * 1_000_000_000 / u64::from(c.mix_rate.max(1));
            self.put(page::DEADLINE, time.saturating_add(ns));
        }
        self.put(page::PERIOD_FRAMES, self.spec.period_frames as u64);
        self.put(page::RING_FRAMES, self.spec.ring_frames as u64);
        self.put(page::UNDERRUNS, st.underruns);
        self.put(page::OVERRUNS, st.overruns);
        self.put(
            page::UNIT,
            st.route
                .as_ref()
                .map_or(u64::MAX, |p| u64::from(p.config().unit)),
        );
        let ring = self.spec.ring_frames as u64;
        let latency = match self.spec.kind {
            Kind::Play => self.client_position().saturating_sub(st.pos).min(ring),
            Kind::Capture | Kind::Tap => st.pos.saturating_sub(self.client_position()).min(ring),
        };
        self.put(page::LATENCY, latency);
        self.put(page::RATE, u64::from(self.spec.rate));
        self.put(page::CYCLES, st.cycles);
        self.put(
            page::GAIN,
            u64::from(if st.mute { 0 } else { st.gain.0 })
                | u64::from(if st.mute { 0 } else { st.gain.1 }) << 8,
        );
        core::sync::atomic::fence(Ordering::Release);
        self.put(page::SEQ, seq.wrapping_add(2) & !1);
    }

    fn publish_now(&self) {
        let st = self.st.lock();
        let cfg = st.route.as_ref().map(|p| p.config());
        self.publish(&st, cfg, now());
    }

    // -----------------------------------------------------------------------------------------
    // The cycle

    /// Wakes whoever waits on the stream, if the cycle said so.
    pub(crate) fn wake_if_pending(&self) {
        if self.wake_pending.swap(false, Ordering::AcqRel) {
            self.waker.wake();
        }
    }

    /// Whether the cycle should run the hardware's playback or capture for this stream.
    pub(crate) fn wants_hardware(&self) -> (bool, bool) {
        let st = self.st.lock();
        if !st.running {
            return (false, false);
        }
        match self.spec.kind {
            Kind::Play => (false, true),
            Kind::Capture => (true, false),
            Kind::Tap => (false, false),
        }
    }

    /// Playback: takes `frames` mix frames from the ring into `out`.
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
        st.device_frames += frames as u64;
        st.cycles += 1;
        if st.running && st.route.is_some() {
            let mch = usize::from(cfg.mix_format.channels);
            let mfb = cfg.mix_format.frame_bytes();
            let fb = self.spec.format.frame_bytes();
            let ring = self.spec.ring_frames as u64;
            if let Some(mut conv) = st.conv.take() {
                // The program's position, read once and bounded to what the ring can hold.
                let mut written = self.client_position();
                if written > st.pos + ring {
                    st.overruns += 1;
                    st.pos = written - ring;
                }
                written = written.max(st.pos);
                let mut buf = core::mem::take(&mut st.buf);
                let mut made = 0usize;
                while made < frames && st.pos < written {
                    let at = (st.pos % ring) as usize;
                    let n = ((written - st.pos).min((ring as usize - at) as u64) as usize)
                        .min(buf.len() / fb);
                    if n == 0 {
                        break;
                    }
                    self.mem.read_at(RING_OFFSET + at * fb, &mut buf[..n * fb]);
                    let (used, p) =
                        conv.convert(&buf[..n * fb], &mut bytes[made * mfb..frames * mfb]);
                    st.pos += (used / fb) as u64;
                    made += p / mfb;
                    if used == 0 && p == 0 {
                        break;
                    }
                }
                st.buf = buf;
                st.conv = Some(conv);
                if made < frames {
                    st.underruns += 1;
                }
                if made > 0 {
                    let got = decode(
                        cfg.mix_format.sample,
                        &bytes[..made * mfb],
                        &mut mixed[..made * mch],
                    );
                    let n = got / mch.max(1);
                    let (l, r) = if st.mute { (0, 0) } else { st.gain };
                    let scale = |v: u8| {
                        let g = Gain::from_percent(v);
                        Gain::from_q16(
                            ((u64::from(g.q16()) * u64::from(pcm_gain.q16())) >> 16) as u32,
                        )
                    };
                    volume::apply(
                        &mut mixed[..n * mch],
                        cfg.mix_format.channels,
                        scale(l),
                        scale(r),
                    );
                    mix_into(&mut out[..n * mch], &mixed[..n * mch]);
                }
            }
        }
        self.publish(&st, Some(cfg), now());
        drop(st);
        self.wake_pending.store(true, Ordering::Release);
    }

    /// Capture or tap: gives the stream `frames` frames of `src` (the device's input or its mix,
    /// in the mix format; `None` is silence).
    pub(crate) fn deliver(
        &self,
        frames: usize,
        cfg: &PcmConfig,
        src: Option<&[i32]>,
        mixed: &mut [i32],
        bytes: &mut [u8],
    ) {
        let mut st = self.st.lock();
        st.device_frames += frames as u64;
        st.cycles += 1;
        if st.running && st.route.is_some() {
            let mch = usize::from(cfg.mix_format.channels);
            let mfb = cfg.mix_format.frame_bytes();
            let fb = self.spec.format.frame_bytes();
            let ring = self.spec.ring_frames as u64;
            if let Some(mut conv) = st.conv.take() {
                let src: &[i32] = match src {
                    Some(i) => &i[..(frames * mch).min(i.len())],
                    None => {
                        mixed[..frames * mch].fill(0);
                        &mixed[..frames * mch]
                    }
                };
                let n = encode(cfg.mix_format.sample, src, &mut bytes[..frames * mfb])
                    * cfg.mix_format.sample.bytes_per_sample();
                let mut buf = core::mem::take(&mut st.buf);
                let mut at = 0usize;
                while at < n {
                    let (used, p) = conv.convert(&bytes[at..n], &mut buf);
                    if used == 0 && p == 0 {
                        break;
                    }
                    at += used;
                    let mut left = p / fb;
                    let mut from = 0usize;
                    while left > 0 {
                        let slot = (st.pos % ring) as usize;
                        let k = left.min(ring as usize - slot);
                        self.mem
                            .write_at(RING_OFFSET + slot * fb, &buf[from * fb..(from + k) * fb]);
                        st.pos += k as u64;
                        from += k;
                        left -= k;
                    }
                }
                st.buf = buf;
                st.conv = Some(conv);
                // The program has not read what the new frames overwrote.
                if st.pos > self.client_position() + ring {
                    st.overruns += 1;
                }
            }
        }
        self.publish(&st, Some(cfg), now());
        drop(st);
        self.wake_pending.store(true, Ordering::Release);
    }
}
