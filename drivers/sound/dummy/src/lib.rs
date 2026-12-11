// SPDX-License-Identifier: BSD-2-Clause
//! `snd_dummy`: a sound device with no hardware, as FreeBSD's `snd_dummy.ko` is. It plays into
//! nothing and records silence, at the pace of the clock: a thread runs the engine's cycle as often
//! as time says a real device would have consumed samples.
//!
//! Like FreeBSD's, it is a module: it attaches once loaded (`kldload snd_dummy`), as the one child
//! `pcm` of `nexus0`, described "Dummy Audio Device", and goes when unloaded.
//!
//! Behavior reference: sys/dev/sound/dummy.c; the recorded results in tests/corpus/freebsd/sound/.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use bus::{AttachCx, AttachError, Driver, DriverDecl, Ident, Ids, StartCx, StopCx, StopReason};
use pcm::format::{Format, SampleFormat};
use sched::{Sleepable, WaitQueue};
use sound::mixer::MixerSpec;
use sound::pcm::{HwSpec, MAX_CYCLE_FRAMES, MemoryFactory, Pcm, PcmConfig};
use sound::ring::{Memory, VecMemory};
use vm::dma::{DmaCoherent, DmaConstraints, DmaTag};

/// The mixer's rate: what `vchanrate` shows.
const RATE: u32 = 48_000;
/// How often the cycle runs, at most.
const PERIOD_NS: u64 = 5_000_000;

/// Channel buffer memory in contiguous pages a program can map.
struct PageMemory(DmaCoherent<u8>);

impl Memory for PageMemory {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn read_at(&self, offset: usize, out: &mut [u8]) {
        self.0.copy_to_slice(offset, out);
    }
    fn write_at(&self, offset: usize, data: &[u8]) {
        self.0.copy_from_slice(offset, data);
    }
    fn physical(&self) -> Option<u64> {
        Some(self.0.phys_addr())
    }
}

fn factory(tag: DmaTag) -> Arc<MemoryFactory> {
    Arc::new(move |len| match tag.coherent::<u8>(len) {
        Ok(m) => {
            let mem = PageMemory(m);
            mem.zero(0, len);
            Arc::new(mem) as Arc<dyn Memory>
        }
        // Without pages to map, the buffer still works for `read` and `write`.
        Err(_) => VecMemory::new(len) as Arc<dyn Memory>,
    })
}

/// The device's cycle thread, and how it is told to end.
struct Runner {
    quit: AtomicBool,
    gone: AtomicBool,
    wake: WaitQueue,
}

fn run(s: &Sleepable, pcm: &Arc<Pcm>, r: &Arc<Runner>) {
    let mut out = alloc::vec![0i32; MAX_CYCLE_FRAMES * 2];
    let mut last = sched::now_ns();
    let mut owed: u64 = 0;
    while !r.quit.load(Ordering::Acquire) {
        let _ = bus::manager().wait_timeout(
            s,
            &r.wake,
            &mut || r.quit.load(Ordering::Acquire),
            PERIOD_NS,
        );
        let now = sched::now_ns();
        owed += now.saturating_sub(last) * u64::from(RATE);
        last = now;
        let mut frames = usize::try_from(owed / 1_000_000_000).unwrap_or(0);
        owed %= 1_000_000_000;
        while frames > 0 {
            let n = pcm.cycle(frames.min(MAX_CYCLE_FRAMES), &mut out, None);
            if n == 0 {
                break;
            }
            frames -= n;
        }
    }
    r.gone.store(true, Ordering::Release);
    r.wake.wake_all();
}

/// `pcmN` of `snd_dummy`.
pub struct PcmDummy {
    pcm: Arc<Pcm>,
    runner: Arc<Runner>,
}

impl core::fmt::Debug for PcmDummy {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PcmDummy")
    }
}

impl Driver for PcmDummy {
    const NAME: &'static str = "pcm";
    const IDS: Ids = Ids::Nexus(&["pcm"]);

    fn describe(_: &Ident) -> String {
        "Dummy Audio Device".into()
    }

    fn attach(cx: &mut AttachCx<'_>) -> Result<Self, AttachError> {
        let tag = cx
            .dma_tag(DmaConstraints::UNLIMITED)
            .map_err(|_| AttachError::Device("no memory for buffers"))?;
        let cfg = PcmConfig {
            unit: cx.unit(),
            desc: "Dummy Audio Device".into(),
            status: "on nexus0".into(),
            hw: HwSpec {
                min_rate: 1,
                max_rate: 2_016_000,
                formats: 0x0001_1010,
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
            mix_rate: RATE,
            alias: Some("dummy".into()),
            attach_info: String::new(),
            hw_buffer: (2048, 1024),
        };
        Ok(Self {
            pcm: Pcm::with_memory(cfg, factory(tag)),
            runner: Arc::new(Runner {
                quit: AtomicBool::new(false),
                gone: AtomicBool::new(false),
                wake: WaitQueue::new(),
            }),
        })
    }

    fn start(&self, cx: &mut StartCx<'_, Self>) -> Result<(), AttachError> {
        let pcm = Arc::clone(&self.pcm);
        let r = Arc::clone(&self.runner);
        sched::spawn("snd_dummy", sched::Priority::KERNEL, move |s| {
            run(s, &pcm, &r)
        })
        .map_err(|_| AttachError::Device("no thread for the cycle"))?;
        sound::registry::add(cx.sleepable(), Arc::clone(&self.pcm));
        Ok(())
    }

    fn stop(&self, cx: &mut StopCx<'_>, _: StopReason) {
        sound::registry::remove(cx.sleepable(), &self.pcm);
        self.runner.quit.store(true, Ordering::Release);
        self.runner.wake.wake_all();
        // The thread ends on its own within a period; it holds what it uses, and `stop` may not
        // sleep.
    }
}

/// The declaration for the build's driver table.
pub const DRIVER: DriverDecl = DriverDecl::of::<PcmDummy>();

/// The `pcm` child of the nexus while the module is loaded.
static CHILD: sync::SpinLock<Option<bus::DeviceId>> = sync::SpinLock::new(None);
static LOADED: AtomicBool = AtomicBool::new(false);

/// Whether `snd_dummy` is loaded.
#[must_use]
pub fn loaded() -> bool {
    LOADED.load(Ordering::Acquire)
}

/// Loads or unloads `snd_dummy` (`kldload snd_dummy`, `kldunload snd_dummy`), under `nexus`: the
/// call returns once the device has attached or detached, as the module's load and unload do.
/// Returns whether it was loaded before.
pub fn set_loaded(s: &Sleepable, nexus: bus::DeviceId, on: bool) -> bool {
    let was = LOADED.swap(on, Ordering::AcqRel);
    if was == on {
        return was;
    }
    let m = bus::manager();
    if on {
        let c = m.add_child(s, nexus, Ident::Nexus("pcm"), None, alloc::vec![], &[]);
        *CHILD.lock() = Some(c);
        m.wait_settled(c, s);
    } else if let Some(c) = CHILD.lock().take() {
        let _ = m.detach(c, bus::DetachReason::Requested, s);
        m.delete_child(c, bus::DetachReason::Forced, s);
    }
    was
}
