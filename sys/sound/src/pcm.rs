// SPDX-License-Identifier: BSD-2-Clause
//! A sound device (FreeBSD's `pcmN`): its mixer, its open channels, and the cycle that moves
//! samples between them and the hardware.
//!
//! The engine never sleeps and never allocates in [`Pcm::cycle`]; everything it needs is made when
//! a channel is opened or configured. A driver calls [`Pcm::cycle`] once per hardware period,
//! from a thread. Behavior reference: sys/dev/sound/pcm/{sound.c,channel.c,dsp.c}.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use pcm::format::{Format, SampleFormat, decode, encode};
use pcm::volume::Gain;
use sync::SpinLock;

use crate::dsp::Dsp;
use crate::mixer::{Mixer, MixerSpec};
use crate::ring::{Memory, VecMemory};

/// What a driver offers.
#[derive(Clone, Copy, Debug)]
pub struct HwSpec {
    pub min_rate: u32,
    pub max_rate: u32,
    /// The formats the hardware takes, as `AFMT_*` bits.
    pub formats: u32,
    pub min_channels: u8,
    pub max_channels: u8,
}

/// A device's description.
pub struct PcmConfig {
    pub unit: u32,
    /// `device_get_desc`.
    pub desc: String,
    /// What `sndstat` says after the description (`on nexus0`).
    pub status: String,
    pub hw: HwSpec,
    pub mixer: MixerSpec,
    /// The format and rate the device mixes in (`vchanformat`, `vchanrate`).
    pub mix_format: Format,
    pub mix_rate: u32,
    /// The name `/dev/dsp.<alias>` links to the device by.
    pub alias: Option<String>,
}

/// Tells whoever waits on a channel that it changed (a thread asleep in `read`, `poll`, `kqueue`).
pub trait Waker: Send + Sync {
    fn wake(&self);
}

/// The most frames one [`Pcm::cycle`] call takes.
pub const MAX_CYCLE_FRAMES: usize = 8192;
/// The largest a channel's buffer grows (`SND_MAXBUFSIZE`'s mapped half).
pub const MAX_BUFFER: usize = 131_072;

/// Makes the memory a channel buffer lives in.
pub type MemoryFactory = dyn Fn(usize) -> Arc<dyn Memory> + Send + Sync;

opaque_debug!(Pcm, PcmConfig);

/// One sound device.
pub struct Pcm {
    pub(crate) cfg: PcmConfig,
    pub(crate) mixer: SpinLock<Mixer>,
    /// The `pcm` mixer control's gain, in `Gain` units, which the cycle reads.
    pcm_gain: AtomicU32,
    dsps: SpinLock<Vec<Arc<Dsp>>>,
    scratch: SpinLock<Scratch>,
    factory: Arc<MemoryFactory>,
    /// Settings in the `dev.pcm.N` tree.
    pub settings: SpinLock<Settings>,
}

/// `dev.pcm.N.*` and the `hw.snd` values the engine uses.
#[derive(Clone, Debug)]
pub struct Settings {
    pub bitperfect: bool,
    pub play_vchans: u32,
    pub rec_vchans: u32,
    /// `hw.snd.latency`.
    pub latency: u8,
    /// `hw.snd.latency_profile`.
    pub latency_profile: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bitperfect: false,
            play_vchans: 1,
            rec_vchans: 1,
            latency: 2,
            latency_profile: 1,
        }
    }
}

/// Buffers the cycle works in, sized once.
struct Scratch {
    mixed: Vec<i32>,
    bytes: Vec<u8>,
    /// The channels the cycle works on, copied from the list so the list's lock is let go.
    active: Vec<Arc<Dsp>>,
}

impl Pcm {
    /// A device with no channels open.
    #[must_use]
    pub fn new(cfg: PcmConfig) -> Arc<Self> {
        Self::with_memory(cfg, Arc::new(|n| VecMemory::new(n) as Arc<dyn Memory>))
    }

    /// A device whose channel buffers `factory` makes.
    #[must_use]
    pub fn with_memory(cfg: PcmConfig, factory: Arc<MemoryFactory>) -> Arc<Self> {
        let ch = usize::from(cfg.mix_format.channels);
        let fb = cfg.mix_format.frame_bytes();
        let pcm_level = cfg.mixer.initial;
        Arc::new(Self {
            mixer: SpinLock::new(Mixer::new(cfg.mixer)),
            pcm_gain: AtomicU32::new(Gain::from_percent(pcm_level).q16()),
            dsps: SpinLock::new(Vec::new()),
            scratch: SpinLock::new(Scratch {
                mixed: alloc::vec![0; MAX_CYCLE_FRAMES * ch],
                bytes: alloc::vec![0; MAX_CYCLE_FRAMES * fb],
                active: Vec::new(),
            }),
            factory,
            settings: SpinLock::new(Settings::default()),
            cfg,
        })
    }

    /// The device's description.
    #[must_use]
    pub fn config(&self) -> &PcmConfig {
        &self.cfg
    }

    /// `pcmN`.
    #[must_use]
    pub fn nameunit(&self) -> String {
        alloc::format!("pcm{}", self.cfg.unit)
    }

    pub(crate) fn alloc_memory(&self, len: usize) -> Arc<dyn Memory> {
        (self.factory)(len)
    }

    /// Recomputes the gain the cycle applies for the `pcm` control (after a level or a mute
    /// changed).
    pub(crate) fn refresh_gain(&self) {
        let l = self.mixer.lock().pcm_level();
        let g = Gain::from_percent(l.left.max(l.right));
        self.pcm_gain.store(g.q16(), Ordering::Relaxed);
    }

    /// Opens a channel set for the directions asked.
    #[must_use]
    pub fn open(self: &Arc<Self>, read: bool, write: bool, waker: Arc<dyn Waker>) -> Arc<Dsp> {
        let d = Dsp::new(Arc::clone(self), read, write, waker);
        // The cycle copies the list into `active` without allocating: room first.
        let mut sc = self.scratch.lock();
        let mut list = self.dsps.lock();
        list.push(Arc::clone(&d));
        let need = list.len();
        drop(list);
        sc.active.reserve(need);
        d
    }

    pub(crate) fn forget(&self, d: &Arc<Dsp>) {
        // Not while a cycle works on the list's copy: `scratch` first, as `open` does.
        let _sc = self.scratch.lock();
        self.dsps.lock().retain(|x| !Arc::ptr_eq(x, d));
    }

    /// Channels open now: `(playing or recording ones)`, for `sndstat`.
    #[must_use]
    pub fn channels(&self) -> Vec<Arc<Dsp>> {
        self.dsps.lock().clone()
    }

    /// Whether any channel is open.
    #[must_use]
    pub fn busy(&self) -> bool {
        !self.dsps.lock().is_empty()
    }

    /// One hardware period of `frames` frames: every running playback channel contributes into the
    /// mix, which goes to `out` (the device's mix format, as 32-bit samples) for the driver to
    /// write to the hardware; every running capture channel takes `input` (the hardware's frames
    /// in the mix format, or silence). Returns how many frames were made, which is `frames` limited
    /// to [`MAX_CYCLE_FRAMES`].
    pub fn cycle(&self, frames: usize, out: &mut [i32], input: Option<&[i32]>) -> usize {
        let ch = usize::from(self.cfg.mix_format.channels);
        let frames = frames.min(MAX_CYCLE_FRAMES).min(out.len() / ch.max(1));
        out[..frames * ch].fill(0);
        let gain = Gain::from_q16(self.pcm_gain.load(Ordering::Relaxed));
        let mut sc = self.scratch.lock();
        let Scratch {
            mixed,
            bytes,
            active,
        } = &mut *sc;
        active.clear();
        {
            let list = self.dsps.lock();
            // `open` reserved room for every channel in the list.
            active.extend(list.iter().cloned());
        }
        for d in active.iter() {
            d.pull(frames, gain, &self.cfg, mixed, bytes, out);
            d.push(frames, &self.cfg, input, mixed, bytes);
        }
        for d in active.iter() {
            d.wake_if_pending();
        }
        active.clear();
        frames
    }

    /// `frames` of the device's mix format as bytes (a driver's helper for writing the hardware).
    #[must_use]
    pub fn encode_mix(&self, mixed: &[i32], dst: &mut [u8]) -> usize {
        encode(self.cfg.mix_format.sample, mixed, dst)
    }

    /// The mix format's samples decoded, for tests and capture.
    #[must_use]
    pub fn decode_mix(&self, src: &[u8], dst: &mut [i32]) -> usize {
        decode(self.cfg.mix_format.sample, src, dst)
    }
}

/// A convenience: `s16le` stereo, what every vchan mixes in by default.
#[must_use]
pub fn default_mix_format() -> Format {
    Format::new(SampleFormat::S16Le, 2)
}
