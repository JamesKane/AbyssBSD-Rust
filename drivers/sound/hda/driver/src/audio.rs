// SPDX-License-Identifier: BSD-2-Clause
//! `pcm` on `hdaa`: the sound device a codec's audio function group becomes. It finds the output
//! path (a pin through to a converter) and the input path, builds the device's mixer from their
//! amplifiers, and runs the engine's cycle from the controller's link position: a thread keeps the
//! output stream's buffer a little ahead of the hardware and takes what the input stream has
//! captured.
//!
//! The streams are fixed at 48 kHz, 16 bits, stereo, as FreeBSD's `hdaa` offers a codec that
//! supports it; the engine's feeders convert for the programs. The position is the stream's link
//! position (`LPIB`), polled, so there is no interrupt to take.
//!
//! Behavior reference: sys/dev/sound/pci/hda/hdaa.c (15.1): `hdaa_audio_setup`, `hdaa_channel_*`,
//! the mixer's controls.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use bus::{AttachCx, AttachError, Driver, DriverDecl, Ident, Ids, StartCx, StopCx, StopReason};
use hda::stream;
use hda::verb;
use hda::{Widget, WidgetKind};
use pcm::format::{Format, SampleFormat};
use sched::{Sleepable, WaitQueue};
use sound::mixer::MixerSpec;
use sound::pcm::{HwSpec, MAX_CYCLE_FRAMES, MemoryFactory, MixerHook, Pcm, PcmConfig};
use sound::ring::{Memory, VecMemory};
use vm::dma::{DmaCoherent, DmaConstraints, DmaTag};

use crate::codec::Group;
use crate::controller::{Dir, Link, Stream};
use crate::names;
use crate::tone::{amp_offset, path_from};

/// The rate, sample size and channels of the streams.
const RATE: u32 = 48_000;
const FRAME_BYTES: usize = 4;
/// Each stream's buffer: 4096 frames (85 ms) in four fragments.
const BUFFER_BYTES: usize = 4096 * FRAME_BYTES;
const FRAGMENTS: usize = 4;
/// How far ahead of the hardware the output buffer is kept (40 ms).
const LEAD_FRAMES: u64 = 1920;
/// The thread's period while a stream runs, and while none does.
const BUSY_NS: u64 = 4_000_000;
const IDLE_NS: u64 = 10_000_000;

/// Mixer control numbers (`SOUND_MIXER_*`).
const VOL: usize = 0;
const PCM: usize = 4;
const LINE: usize = 6;
const MIC: usize = 7;
const REC: usize = 11;

/// A path through the graph: nodes from the pin to the converter, and for each but the last the
/// index of its connection that leads on.
#[derive(Debug)]
struct Path {
    nodes: Vec<(u8, u8)>,
}

impl Path {
    fn pin(&self) -> u8 {
        self.nodes.first().map_or(0, |n| n.0)
    }

    fn converter(&self) -> u8 {
        self.nodes.last().map_or(0, |n| n.0)
    }
}

/// An amplifier a mixer control sets: the node, whether it is the output amplifier (else the
/// input one at `index`), and how many steps above zero it has.
#[derive(Clone, Copy, Debug)]
struct Amp {
    nid: u8,
    output: bool,
    index: u8,
    steps: u8,
    mute: bool,
}

/// What the function group offers, as the paths and controls the device uses.
#[derive(Debug)]
struct Layout {
    out: Option<Path>,
    inp: Option<Path>,
    /// The output pin is digital.
    digital: bool,
    vol: Option<Amp>,
    rec: Option<Amp>,
    line: Option<Amp>,
    mic: Option<Amp>,
    /// The input pin's kind: `LINE` or `MIC`.
    input_kind: usize,
}

fn pin_cap(g: &Group, s: &Sleepable, nid: u8) -> u32 {
    g.link
        .command(
            s,
            verb::get_parameter(g.link.cad, nid, stream::PARAM_PIN_CAP),
        )
        .unwrap_or(0)
}

/// The pin's default device, bits 23:20 of its configuration.
fn device_of(w: &Widget) -> u8 {
    (w.config_default >> 20 & 0xf) as u8
}

/// The pin's connectivity, bits 31:30: 1 is "no physical connection".
fn unconnected(w: &Widget) -> bool {
    w.config_default >> 30 == 1
}

/// The output path: the best output pin with a converter behind it.
fn find_output(g: &Group, s: &Sleepable) -> Option<(Path, bool)> {
    let f = &g.function;
    let mut best: Option<(Path, bool, u8)> = None;
    for w in f.widgets.iter().filter(|w| w.kind == WidgetKind::Pin) {
        let cap = pin_cap(g, s, w.nid);
        if cap & (1 << 4) == 0 || unconnected(w) {
            continue;
        }
        let Some(p) = path_from(f, w) else { continue };
        let digital = cap & (1 << 7) != 0 || cap & (1 << 24) != 0;
        // Analog first (lowest association and sequence by node order).
        let rank = u8::from(!digital);
        let nodes = p
            .nodes
            .iter()
            .enumerate()
            .map(|(i, &nid)| {
                let idx = f
                    .widget(nid)
                    .and_then(|w| {
                        p.nodes
                            .get(i + 1)
                            .and_then(|n| w.connections.iter().position(|c| c == n))
                    })
                    .map_or(0, |i| u8::try_from(i).unwrap_or(0));
                (nid, idx)
            })
            .collect();
        if best.as_ref().is_none_or(|b| rank > b.2) {
            best = Some((Path { nodes }, digital, rank));
        }
    }
    best.map(|(p, d, _)| (p, d))
}

/// The input path: from an input converter back to an input pin, listed from the pin. Each node's
/// index is its connection that leads to the node before it (nearer the pin).
fn find_input(g: &Group, s: &Sleepable) -> Option<(Path, usize)> {
    let f = &g.function;
    for adc in f.widgets.iter().filter(|w| w.kind == WidgetKind::Input) {
        // A depth-first walk of the connections, at most four steps from the converter.
        let mut stack: Vec<Vec<u8>> = alloc::vec![alloc::vec![adc.nid]];
        while let Some(chain) = stack.pop() {
            let Some(&last) = chain.last() else { continue };
            let Some(w) = f.widget(last) else { continue };
            if w.kind == WidgetKind::Pin && chain.len() > 1 {
                let cap = pin_cap(g, s, w.nid);
                if cap & (1 << 5) == 0 || unconnected(w) {
                    continue;
                }
                let rev: Vec<u8> = chain.iter().rev().copied().collect();
                let nodes = (0..rev.len())
                    .map(|i| {
                        let sel = if i == 0 {
                            0
                        } else {
                            f.widget(rev[i])
                                .and_then(|n| n.connections.iter().position(|&c| c == rev[i - 1]))
                                .map_or(0, |p| u8::try_from(p).unwrap_or(0))
                        };
                        (rev[i], sel)
                    })
                    .collect();
                let kind = if device_of(w) == 0xa { MIC } else { LINE };
                return Some((Path { nodes }, kind));
            }
            if chain.len() >= 5 {
                continue;
            }
            for &c in w.connections.iter().rev() {
                if !chain.contains(&c) {
                    let mut next = chain.clone();
                    next.push(c);
                    stack.push(next);
                }
            }
        }
    }
    None
}

/// An amplifier of `nid`, if it has one on the side asked: its steps and mute capability. A widget
/// that defers its amplifier's parameters to the function group asks it.
fn amp_of(g: &Group, s: &Sleepable, w: &Widget, output: bool, index: u8) -> Option<Amp> {
    let (has, param) = if output {
        (w.caps & (1 << 2) != 0, 0x12u8)
    } else {
        (w.caps & (1 << 1) != 0, 0x0du8)
    };
    if !has {
        return None;
    }
    let from = if w.caps & (1 << 3) != 0 {
        w.nid
    } else {
        g.function.nid
    };
    let c = g
        .link
        .command(s, verb::get_parameter(g.link.cad, from, param))?;
    let steps = (c >> 8 & 0x7f) as u8;
    Some(Amp {
        nid: w.nid,
        output,
        index,
        steps,
        mute: c >> 31 != 0,
    })
}

fn layout(g: &Group, s: &Sleepable) -> Layout {
    let f = &g.function;
    let (out, digital) = match find_output(g, s) {
        Some((p, d)) => (Some(p), d),
        None => (None, false),
    };
    let (inp, input_kind) = match find_input(g, s) {
        Some((p, k)) => (Some(p), k),
        None => (None, LINE),
    };
    // The output amplifier the master volume sets: the first on the path from the pin.
    let vol = out.as_ref().and_then(|p| {
        p.nodes
            .iter()
            .find_map(|&(nid, _)| f.widget(nid).and_then(|w| amp_of(g, s, w, true, 0)))
    });
    // The record level: the input converter's input amplifier on the connection the path uses.
    let rec = inp.as_ref().and_then(|p| {
        let &(adc, _) = p.nodes.last()?;
        let &(prev, _) = p.nodes.get(p.nodes.len().checked_sub(2)?)?;
        let w = f.widget(adc)?;
        let index = w.connections.iter().position(|&c| c == prev).unwrap_or(0);
        amp_of(g, s, w, false, u8::try_from(index).unwrap_or(0))
    });
    // The pin's own input amplifier is the line or microphone level.
    let pin_amp = inp
        .as_ref()
        .and_then(|p| f.widget(p.pin()).and_then(|w| amp_of(g, s, w, false, 0)));
    let (line, mic) = if input_kind == MIC {
        (None, pin_amp)
    } else {
        (pin_amp, None)
    };
    Layout {
        out,
        inp,
        digital,
        vol,
        rec,
        line,
        mic,
        input_kind,
    }
}

/// A converter's description as `sndstat` names it.
fn description(link: &Link, digital: bool) -> String {
    let kind = if digital { "Digital" } else { "Analog" };
    alloc::format!("{} ({kind})", names::codec(link.vendor, link.device))
}

/// The mixer FreeBSD builds for the layout: `vol` and `pcm` when it can play, the input pin's
/// control and `rec` when it can record.
fn mixer_spec(l: &Layout) -> MixerSpec {
    let mut dev = 0u32;
    let mut rec = 0u32;
    if l.out.is_some() {
        dev |= 1 << VOL | 1 << PCM;
    }
    if l.inp.is_some() {
        dev |= 1 << l.input_kind | 1 << REC;
        rec |= 1 << l.input_kind;
    }
    MixerSpec {
        devmask: dev,
        recmask: rec,
        stereodevs: dev,
        caps: dev,
        multiple_sources: false,
        recsrc: rec,
        initial: 100,
    }
}

/// Programs one side's amplifier for `percent`.
fn set_amp(link: &Link, s: &Sleepable, a: &Amp, left: u8, right: u8, muted: bool) {
    let cad = link.cad;
    let one = |sides: (bool, bool), pct: u8| {
        let _ = link.command(
            s,
            stream::set_amp(
                cad,
                a.nid,
                a.output,
                a.index,
                sides,
                stream::amp_step(a.steps, pct),
                muted && a.mute,
            ),
        );
    };
    one((true, false), left);
    one((false, true), right);
}

/// What the hook leaves for the thread: a level per control, and which changed.
struct Pending {
    levels: [AtomicU32; 16],
    dirty: AtomicU32,
    mute: AtomicU32,
    mute_dirty: AtomicBool,
    recsrc: AtomicU32,
    recsrc_dirty: AtomicBool,
}

impl MixerHook for Pending {
    fn level(&self, dev: usize, left: u8, right: u8) {
        if let Some(l) = self.levels.get(dev) {
            l.store(u32::from(left) << 8 | u32::from(right), Ordering::Release);
            self.dirty.fetch_or(1 << dev, Ordering::AcqRel);
        }
    }

    fn mute(&self, mask: u32) {
        self.mute.store(mask, Ordering::Release);
        self.mute_dirty.store(true, Ordering::Release);
    }

    fn recsrc(&self, mask: u32) {
        self.recsrc.store(mask, Ordering::Release);
        self.recsrc_dirty.store(true, Ordering::Release);
    }
}

/// The streams the thread has open.
struct OutState {
    stream: Stream,
    /// Frames written into the buffer, and bytes the hardware has moved, since the start.
    written: u64,
    moved: u64,
    last: u32,
}

struct InState {
    stream: Stream,
    delivered: u64,
    moved: u64,
    last: u32,
}

/// The device: what the thread and the mixer hook both need.
struct Device {
    group: Arc<Group>,
    pcm: Arc<Pcm>,
    layout: Layout,
    pending: Arc<Pending>,
    quit: AtomicBool,
    wake: WaitQueue,
}

impl Device {
    fn link(&self) -> &Link {
        &self.group.link
    }

    /// Opens the codec's path and the converter's stream, then starts the DMA.
    fn path_up(&self, s: &Sleepable, path: &Path, out: bool) {
        let link = self.link();
        let cad = link.cad;
        let f = &self.group.function;
        for (i, &(nid, sel)) in path.nodes.iter().enumerate() {
            let Some(w) = f.widget(nid) else { continue };
            let _ = link.command(s, verb::set_power_state(cad, nid, verb::POWER_D0));
            if w.connections.len() > 1 && (out || i > 0) {
                // The selector takes the connection the path runs by.
                let _ = link.command(s, stream::set_connection_select(cad, nid, sel));
            }
            if out {
                if w.caps & (1 << 2) != 0 && w.kind != WidgetKind::Pin {
                    let g = amp_offset(link, s, w, f.nid, 0x12);
                    let _ = link.command(s, stream::set_output_amp(cad, nid, g));
                }
            } else if w.caps & (1 << 1) != 0 && i != 0 {
                // The input amplifier of the connection the path comes in by, at 0 dB.
                let g = amp_offset(link, s, w, f.nid, 0x0d);
                let _ = link.command(s, stream::set_input_amp(cad, nid, sel, g));
            }
        }
        let pin = path.pin();
        let control = if out { stream::PIN_OUT_ENABLE } else { 1 << 5 };
        let _ = link.command(s, stream::set_pin_control(cad, pin, control));
        if out {
            let _ = link.command(s, stream::set_eapd(cad, pin, 2));
        }
    }

    fn apply(&self, s: &Sleepable, dev: usize, left: u8, right: u8) {
        let muted = self.pending.mute.load(Ordering::Acquire) & (1 << dev) != 0;
        let amp = match dev {
            VOL => self.layout.vol,
            REC => self.layout.rec,
            LINE => self.layout.line,
            MIC => self.layout.mic,
            _ => None,
        };
        if let Some(a) = amp {
            set_amp(self.link(), s, &a, left, right, muted);
        }
    }

    /// Applies the mixer changes the hook left.
    fn mixer(&self, s: &Sleepable) {
        let dirty = self.pending.dirty.swap(0, Ordering::AcqRel);
        for dev in 0..16 {
            if dirty & (1 << dev) != 0 {
                let v = self.pending.levels[dev].load(Ordering::Acquire);
                let [right, left, ..] = v.to_le_bytes();
                self.apply(s, dev, left, right);
            }
        }
        if self.pending.mute_dirty.swap(false, Ordering::AcqRel) {
            for dev in [VOL, REC, LINE, MIC] {
                let v = self.pending.levels[dev].load(Ordering::Acquire);
                let [right, left, ..] = v.to_le_bytes();
                self.apply(s, dev, left, right);
            }
        }
    }
}

fn frame_format() -> Option<u16> {
    stream::format(RATE, 16, 2)
}

/// One pass of the thread's work: streams up or down as channels open and close, the output
/// buffer topped up, the captured frames handed to the engine.
fn service(
    s: &Sleepable,
    d: &Device,
    ctlr: &Arc<crate::controller::Controller>,
    out: &mut Option<OutState>,
    inn: &mut Option<InState>,
    scratch: &mut Scratch,
) {
    let chans = d.pcm.channels();
    let want_in = chans.iter().any(|c| c.open_for().0);
    let want_out = chans.iter().any(|c| c.open_for().1);
    let link = d.link();
    let cad = link.cad;
    let Some(format) = frame_format() else { return };

    if want_out
        && out.is_none()
        && let Some(path) = &d.layout.out
    {
        match ctlr.open_stream(Dir::Out, BUFFER_BYTES, FRAGMENTS, format) {
            Ok(st) => {
                d.path_up(s, path, true);
                let conv = path.converter();
                let _ = link.command(s, stream::set_converter_format(cad, conv, format));
                let _ = link.command(s, stream::set_stream_channel(cad, conv, st.tag, 0));
                st.fill(0);
                *out = Some(OutState {
                    stream: st,
                    written: 0,
                    moved: 0,
                    last: 0,
                });
                // The lead goes in before the DMA starts.
                if let Some(o) = out.as_mut() {
                    top_up(d, o, scratch);
                    o.stream.start();
                }
            }
            Err(e) => bus::manager().log(format_args!("pcm: the output stream: {e}")),
        }
    }
    if want_in
        && inn.is_none()
        && let Some(path) = &d.layout.inp
    {
        match ctlr.open_stream(Dir::In, BUFFER_BYTES, FRAGMENTS, format) {
            Ok(st) => {
                d.path_up(s, path, false);
                let conv = path.converter();
                let _ = link.command(s, stream::set_converter_format(cad, conv, format));
                let _ = link.command(s, stream::set_stream_channel(cad, conv, st.tag, 0));
                st.fill(0);
                st.start();
                *inn = Some(InState {
                    stream: st,
                    delivered: 0,
                    moved: 0,
                    last: 0,
                });
            }
            Err(e) => bus::manager().log(format_args!("pcm: the input stream: {e}")),
        }
    }

    if let Some(o) = out.as_mut() {
        let pos = o.stream.position();
        let bytes = o.stream.bytes as u64;
        o.moved += (u64::from(pos) + bytes - u64::from(o.last)) % bytes;
        o.last = pos;
        if want_out {
            top_up(d, o, scratch);
        } else if o.moved / FRAME_BYTES as u64 >= o.written {
            // Everything queued has played: let go of the stream.
            if let Some(path) = &d.layout.out {
                let _ = link.command(s, stream::set_stream_channel(cad, path.converter(), 0, 0));
            }
            *out = None;
        }
    }
    if let Some(i) = inn.as_mut() {
        let pos = i.stream.position();
        let bytes = i.stream.bytes as u64;
        i.moved += (u64::from(pos) + bytes - u64::from(i.last)) % bytes;
        i.last = pos;
        if want_in {
            take_in(d, i, scratch);
        } else {
            if let Some(path) = &d.layout.inp {
                let _ = link.command(s, stream::set_stream_channel(cad, path.converter(), 0, 0));
            }
            *inn = None;
        }
    }
}

/// The thread's buffers, made once.
struct Scratch {
    mixed: Vec<i32>,
    bytes: Vec<u8>,
}

/// Keeps the output buffer [`LEAD_FRAMES`] ahead of the hardware.
fn top_up(d: &Device, o: &mut OutState, sc: &mut Scratch) {
    let played = o.moved / FRAME_BYTES as u64;
    // The thread was late and the hardware went past what was written: it played old frames.
    if played > o.written {
        o.written = played;
    }
    let mut need = (played + LEAD_FRAMES).saturating_sub(o.written);
    let size = o.stream.bytes;
    while need > 0 {
        let n = usize::try_from(need)
            .unwrap_or(usize::MAX)
            .min(MAX_CYCLE_FRAMES);
        let n = d.pcm.cycle_play(n, &mut sc.mixed);
        if n == 0 {
            break;
        }
        // `encode_mix` counts samples; the buffer takes bytes.
        let samples = d.pcm.encode_mix(&sc.mixed[..n * 2], &mut sc.bytes);
        let len = samples * (FRAME_BYTES / 2);
        let mut at = usize::try_from(o.written * FRAME_BYTES as u64 % size as u64).unwrap_or(0);
        let mut rest = &sc.bytes[..len];
        while !rest.is_empty() {
            let take = rest.len().min(size - at);
            o.stream.write(at, &rest[..take]);
            at = (at + take) % size;
            rest = &rest[take..];
        }
        o.written += n as u64;
        need -= n as u64;
    }
}

/// Hands the engine the frames the input stream has captured since the last pass.
fn take_in(d: &Device, i: &mut InState, sc: &mut Scratch) {
    let captured = i.moved / FRAME_BYTES as u64;
    let size = i.stream.bytes;
    // More than a buffer's worth went by: the oldest is gone.
    let cap_frames = (size / FRAME_BYTES) as u64;
    if captured - i.delivered > cap_frames {
        i.delivered = captured - cap_frames;
    }
    while captured > i.delivered {
        let n = usize::try_from(captured - i.delivered)
            .unwrap_or(usize::MAX)
            .min(MAX_CYCLE_FRAMES);
        let mut at = usize::try_from(i.delivered * FRAME_BYTES as u64 % size as u64).unwrap_or(0);
        let mut got = 0usize;
        while got < n * FRAME_BYTES {
            let take = (n * FRAME_BYTES - got).min(size - at);
            i.stream.read(at, &mut sc.bytes[got..got + take]);
            at = (at + take) % size;
            got += take;
        }
        let _ = d
            .pcm
            .decode_mix(&sc.bytes[..n * FRAME_BYTES], &mut sc.mixed[..n * 2]);
        let done = d.pcm.cycle_rec(n, Some(&sc.mixed[..n * 2]));
        if done == 0 {
            break;
        }
        i.delivered += done as u64;
    }
}

fn run(s: &Sleepable, d: &Arc<Device>) {
    let Some(ctlr) = d.link().controller() else {
        return;
    };
    let mut out: Option<OutState> = None;
    let mut inn: Option<InState> = None;
    let mut sc = Scratch {
        mixed: alloc::vec![0i32; MAX_CYCLE_FRAMES * 2],
        bytes: alloc::vec![0u8; MAX_CYCLE_FRAMES * FRAME_BYTES],
    };
    // The levels the mixer starts at, set on the hardware.
    for dev in [VOL, REC, LINE, MIC] {
        if let Some((left, right)) = d.pcm.level(dev) {
            d.pending.levels[dev].store(u32::from(left) << 8 | u32::from(right), Ordering::Release);
            d.pending.dirty.fetch_or(1 << dev, Ordering::AcqRel);
        }
    }
    while !d.quit.load(Ordering::Acquire) {
        let busy = out.is_some() || inn.is_some();
        let _ = bus::manager().wait_timeout(
            s,
            &d.wake,
            &mut || d.quit.load(Ordering::Acquire),
            if busy { BUSY_NS } else { IDLE_NS },
        );
        d.mixer(s);
        service(s, d, &ctlr, &mut out, &mut inn, &mut sc);
    }
    // Streams stop as they drop; the converters stop listening.
    if let Some(path) = &d.layout.out
        && out.is_some()
    {
        let _ = d.link().command(
            s,
            stream::set_stream_channel(d.link().cad, path.converter(), 0, 0),
        );
    }
    drop(out);
    drop(inn);
}

/// What `hdaa` hands the `pcm` it makes.
#[derive(Debug)]
pub(crate) struct PcmSeed {
    pub(crate) group: Arc<Group>,
    /// The audio function group's unit (`hdaa0`).
    pub(crate) hdaa_unit: u32,
}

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
        Err(_) => VecMemory::new(len) as Arc<dyn Memory>,
    })
}

/// `pcmN` of a codec.
pub(crate) struct HdaPcm {
    dev: Arc<Device>,
}

impl core::fmt::Debug for HdaPcm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("HdaPcm")
    }
}

impl Driver for HdaPcm {
    const NAME: &'static str = "pcm";
    const IDS: Ids = Ids::Nexus(&["hdapcm"]);
    // The face prints FreeBSD's one line (with `at nid ...`).
    const ANNOUNCE: bus::Announce = bus::Announce::Quiet;

    fn describe(_: &Ident) -> String {
        "HDA Audio".into()
    }

    fn describe_with(_: &Ident, bus_data: Option<&(dyn Any + Send + Sync)>) -> String {
        match bus_data.and_then(|d| d.downcast_ref::<PcmSeed>()) {
            Some(p) => description(&p.group.link, false),
            None => "HDA Audio".into(),
        }
    }

    fn attach(cx: &mut AttachCx<'_>) -> Result<Self, AttachError> {
        let seed = cx.bus_data_arc::<PcmSeed>().ok_or(AttachError::Decline)?;
        let s = cx.sleepable();
        let group = Arc::clone(&seed.group);
        let l = layout(&group, s);
        if l.out.is_none() && l.inp.is_none() {
            return Err(AttachError::Decline);
        }
        let tag = cx
            .dma_tag(DmaConstraints::UNLIMITED)
            .map_err(|_| AttachError::Device("no memory for buffers"))?;
        let pins: Vec<u8> = [l.out.as_ref(), l.inp.as_ref()]
            .into_iter()
            .flatten()
            .map(Path::pin)
            .collect();
        let at = match pins.as_slice() {
            [a, b] => alloc::format!("at nid {a} and {b}"),
            [a] => alloc::format!("at nid {a}"),
            _ => String::new(),
        };
        let desc = description(&group.link, l.digital);
        let cfg = PcmConfig {
            unit: cx.unit(),
            desc: desc.clone(),
            status: alloc::format!("on hdaa{}", seed.hdaa_unit),
            hw: HwSpec {
                min_rate: 1,
                max_rate: 2_016_000,
                formats: 0x10,
                min_channels: 2,
                max_channels: 2,
            },
            mixer: mixer_spec(&l),
            mix_format: Format::new(SampleFormat::S16Le, 2),
            mix_rate: RATE,
            alias: None,
            // Ours is a polled ring, not FreeBSD's 512 bytes with an interrupt per block.
            hw_buffer: (
                u32::try_from(BUFFER_BYTES).unwrap_or(0),
                u32::try_from(BUFFER_BYTES / FRAGMENTS).unwrap_or(0),
            ),
            attach_info: alloc::format!(" {at} on hdaa{}", seed.hdaa_unit),
        };
        let pcm = Pcm::with_memory(cfg, factory(tag));
        // FreeBSD's mixer starts the master volume at 40 percent and everything else at full.
        pcm.set_levels(&[
            (VOL, 40, 40),
            (PCM, 100, 100),
            (LINE, 100, 100),
            (MIC, 100, 100),
            (REC, 100, 100),
        ]);
        let pending = Arc::new(Pending {
            levels: core::array::from_fn(|_| AtomicU32::new(0)),
            dirty: AtomicU32::new(0),
            mute: AtomicU32::new(0),
            mute_dirty: AtomicBool::new(false),
            recsrc: AtomicU32::new(0),
            recsrc_dirty: AtomicBool::new(false),
        });
        pcm.set_mixer_hook(pending.clone());
        Ok(Self {
            dev: Arc::new(Device {
                group,
                pcm,
                layout: l,
                pending,
                quit: AtomicBool::new(false),
                wake: WaitQueue::new(),
            }),
        })
    }

    fn start(&self, cx: &mut StartCx<'_, Self>) -> Result<(), AttachError> {
        let d = Arc::clone(&self.dev);
        sched::spawn("hda-pcm", sched::Priority::KERNEL, move |s| run(s, &d))
            .map_err(|_| AttachError::Device("no thread for the cycle"))?;
        sound::registry::add(cx.sleepable(), Arc::clone(&self.dev.pcm));
        Ok(())
    }

    fn stop(&self, cx: &mut StopCx<'_>, _: StopReason) {
        sound::registry::remove(cx.sleepable(), &self.dev.pcm);
        self.dev.quit.store(true, Ordering::Release);
        self.dev.wake.wake_all();
        // The thread ends on its own within a period, dropping the streams; `stop` may not sleep.
    }
}

/// The declaration for the build's driver table.
pub const HDAPCM: DriverDecl = DriverDecl::of::<HdaPcm>();
