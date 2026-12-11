// SPDX-License-Identifier: BSD-2-Clause
//! `hdac`: a High Definition Audio controller. It resets the link, runs
//! the command and response rings, finds the codecs that came out of reset,
//! and sends their verbs one at a time, polled as FreeBSD's
//! `hdac_send_command` does.
//!
//! Streams, the DMA position buffer, and interrupts (unsolicited responses,
//! the response-count interrupt) wait for the sound engine; with
//! `INTCTL` left at zero the controller raises none.
//!
//! Behavior reference: sys/dev/sound/pci/hda/hdac.c (15.1).

use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use bus::{
    AttachCx, AttachError, Driver, DriverDecl, Ident, Ids, Resource, StartCx, StopCx, StopReason,
};
use devtree::ids::PciId;
use hda::reg::{self, Caps};
use hda::stream;
use hda::verb;
use pci::bus::PciChild;
use regs::Bytes;
use sched::Sleepable;
use sched::lock::{LockClass, Mutex};
use vm::dma::{Coherency, DmaCoherent, DmaConstraints, DmaTag};

use crate::names;

static RING_LOCK: LockClass = LockClass::new("hdac ring", 500);

/// A command that gets no response within this many 10 us polls timed out
/// (`hdac_send_command`: 100 ms).
const POLLS: u32 = 10_000;

/// The command and response rings, and where each stands.
struct Rings {
    corb: DmaCoherent<u32>,
    rirb: DmaCoherent<u32>,
    corb_size: u16,
    rirb_size: u16,
    corb_wp: u16,
    rirb_rp: u16,
    /// Unsolicited responses that arrived while a command waited. They
    /// are counted and dropped until the sound engine can take them.
    unsolicited: u32,
}

/// One controller: its registers and rings. The codecs' drivers reach it
/// through [`Link`]s that hold it weakly, so detaching the controller
/// never waits on them.
pub(crate) struct Controller {
    mmio: bus::MmioGrant<Bytes>,
    caps: Caps,
    rings: Mutex<Rings>,
    /// For the stream buffers.
    tag: DmaTag,
    /// The first output stream and the first input stream are in use.
    busy: [core::sync::atomic::AtomicBool; 2],
}

impl core::fmt::Debug for Controller {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Controller")
            .field("caps", &self.caps)
            .finish_non_exhaustive()
    }
}

/// The low 32 bits of an address (a ring's base register takes it in halves).
fn low(a: u64) -> u32 {
    u32::try_from(a & 0xffff_ffff).unwrap_or_default()
}

fn delay_us(us: u64) {
    bus::manager().delay_us(us);
}

impl Controller {
    /// Resets the link (`hdac_reset`): stops every DMA engine, puts the
    /// controller in reset for at least 100 us, and, if `wakeup`, takes it
    /// out again and waits for the codecs' own reset (521 us at least).
    fn reset(&self, wakeup: bool) -> Result<(), &'static str> {
        let m = &*self.mmio;
        for i in 0..self.caps.streams() {
            m.write32(reg::SD_BASE + i * reg::SD_STEP, 0);
        }
        m.write8(reg::CORBCTL, 0);
        m.write8(reg::RIRBCTL, 0);
        m.write32(reg::DPLBASE, 0);
        m.write32(reg::DPUBASE, 0);
        m.write32(reg::GCTL, m.read32(reg::GCTL) & !reg::GCTL_CRST);
        if !self.wait_crst(false) {
            return Err("unable to put the controller in reset");
        }
        if !wakeup {
            return Ok(());
        }
        delay_us(100);
        m.write32(reg::GCTL, m.read32(reg::GCTL) | reg::GCTL_CRST);
        if !self.wait_crst(true) {
            return Err("the controller is stuck in reset");
        }
        delay_us(1000);
        Ok(())
    }

    fn wait_crst(&self, want: bool) -> bool {
        for _ in 0..POLLS {
            if (self.mmio.read32(reg::GCTL) & reg::GCTL_CRST != 0) == want {
                return true;
            }
            delay_us(10);
        }
        false
    }

    /// Sends `verb` to codec `cad` and waits for its response (`None` if
    /// none came in 100 ms).
    pub(crate) fn command(&self, s: &Sleepable, cad: u8, verb: u32) -> Option<u32> {
        if usize::from(cad) >= reg::CODEC_MAX {
            return None;
        }
        let mut r = self.rings.lock(s);
        let m = &*self.mmio;
        let verb = verb & 0x0fff_ffff | u32::from(cad) << 28;
        r.corb_wp = (r.corb_wp + 1) % r.corb_size;
        let wp = r.corb_wp;
        r.corb.write(usize::from(wp), verb.to_le());
        m.write16(reg::CORBWP, wp);
        for _ in 0..POLLS {
            // The write pointer is eight bits; a ring has at most 256
            // entries.
            let rirbwp = u16::from(m.read8(reg::RIRBWP));
            let mut got = None;
            while r.rirb_rp != rirbwp % r.rirb_size {
                r.rirb_rp = (r.rirb_rp + 1) % r.rirb_size;
                let at = usize::from(r.rirb_rp) * 2;
                let resp = u32::from_le(r.rirb.read(at));
                let ex = u32::from_le(r.rirb.read(at + 1));
                if ex & 0x10 != 0 {
                    r.unsolicited = r.unsolicited.wrapping_add(1);
                } else if ex & 0xf == u32::from(cad) {
                    got = Some(resp);
                }
            }
            if got.is_some() {
                return got;
            }
            delay_us(10);
        }
        None
    }
}

/// Which way a stream moves samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dir {
    /// Memory to the codec.
    Out,
    /// The codec to memory.
    In,
}

impl Dir {
    fn slot(self) -> usize {
        match self {
            Self::Out => 0,
            Self::In => 1,
        }
    }
}

/// A stream: its buffer and descriptor list in DMA memory, and which descriptor and stream number
/// it runs on. Dropping it stops the stream.
pub(crate) struct Stream {
    ctlr: Arc<Controller>,
    dir: Dir,
    /// The stream descriptor's byte offset.
    sd: usize,
    /// The stream number the converters listen for.
    pub(crate) tag: u8,
    /// The buffer's length in bytes.
    pub(crate) bytes: usize,
    _bdl: DmaCoherent<u32>,
    data: DmaCoherent<u8>,
}

impl Stream {
    /// The link position: bytes the DMA engine has moved through the buffer.
    pub(crate) fn position(&self) -> u32 {
        self.ctlr.mmio.read32(self.sd + stream::SD_LPIB)
    }

    /// The stream's status register.
    pub(crate) fn status(&self) -> u8 {
        self.ctlr.mmio.read8(self.sd + stream::SD_STS)
    }

    /// The stream's control register (low byte).
    pub(crate) fn control(&self) -> u8 {
        self.ctlr.mmio.read8(self.sd + stream::SD_CTL0)
    }

    /// Starts the DMA engine.
    pub(crate) fn start(&self) {
        let m = &*self.ctlr.mmio;
        m.write8(
            self.sd + stream::SD_STS,
            stream::STS_DESE | stream::STS_FIFOE | stream::STS_BCIS,
        );
        m.write8(
            self.sd + stream::SD_CTL0,
            m.read8(self.sd + stream::SD_CTL0) | stream::CTL_RUN,
        );
    }

    /// Stops the DMA engine.
    pub(crate) fn stop(&self) {
        let m = &*self.ctlr.mmio;
        let ctl = m.read8(self.sd + stream::SD_CTL0);
        m.write8(
            self.sd + stream::SD_CTL0,
            ctl & !(stream::CTL_RUN | stream::CTL_IOCE),
        );
    }

    /// Copies `data` into the buffer at `offset` (which wraps: the caller splits at the end).
    pub(crate) fn write(&self, offset: usize, data: &[u8]) {
        self.data.copy_from_slice(offset, data);
    }

    /// Copies from the buffer at `offset` into `out`.
    pub(crate) fn read(&self, offset: usize, out: &mut [u8]) {
        self.data.copy_to_slice(offset, out);
    }

    /// Fills the whole buffer with `byte`.
    pub(crate) fn fill(&self, byte: u8) {
        let zeros = alloc::vec![byte; self.bytes];
        self.data.copy_from_slice(0, &zeros);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop();
        self.ctlr.busy[self.dir.slot()].store(false, core::sync::atomic::Ordering::Release);
    }
}

impl Controller {
    /// Resets stream descriptor `sd` (`hdac_stream_reset`).
    fn stream_reset(&self, sd: usize) -> bool {
        let m = &*self.mmio;
        let at = sd + stream::SD_CTL0;
        m.write8(at, m.read8(at) | stream::CTL_SRST);
        let mut ok = false;
        for _ in 0..1000 {
            if m.read8(at) & stream::CTL_SRST != 0 {
                ok = true;
                break;
            }
            delay_us(10);
        }
        if !ok {
            return false;
        }
        m.write8(at, m.read8(at) & !stream::CTL_SRST);
        for _ in 0..1000 {
            if m.read8(at) & stream::CTL_SRST == 0 {
                return true;
            }
            delay_us(10);
        }
        false
    }

    /// Opens the first stream of direction `dir`: a buffer of `bytes` (a multiple of `fragments`
    /// 128-byte units) round and round, in `fragments` equal descriptors, carrying `format`. The
    /// stream is stopped; no interrupt is enabled.
    pub(crate) fn open_stream(
        self: &Arc<Self>,
        dir: Dir,
        bytes: usize,
        fragments: usize,
        format: u16,
    ) -> Result<Stream, &'static str> {
        use core::sync::atomic::Ordering;
        if bytes == 0 || fragments == 0 || fragments > 256 || !bytes.is_multiple_of(fragments * 128)
        {
            return Err("the buffer is not a whole number of 128-byte units per fragment");
        }
        let index = match dir {
            Dir::Out => stream::output_index(self.caps, 0),
            Dir::In => stream::input_index(self.caps, 0),
        }
        .ok_or("no such stream")?;
        if self.busy[dir.slot()].swap(true, Ordering::AcqRel) {
            return Err("the stream is in use");
        }
        let built = (|| {
            let bdl = self
                .tag
                .coherent::<u32>(fragments * 4)
                .map_err(|_| "no memory for the buffer descriptor list")?;
            let buf = self
                .tag
                .coherent::<u8>(bytes)
                .map_err(|_| "no memory for the buffer")?;
            Ok::<_, &'static str>((bdl, buf))
        })();
        let (bdl, buf) = match built {
            Ok(b) => b,
            Err(e) => {
                self.busy[dir.slot()].store(false, Ordering::Release);
                return Err(e);
            }
        };
        let sd = stream::descriptor(index);
        let frag = bytes / fragments;
        let at = buf.bus_addr();
        for i in 0..fragments {
            let e = stream::bdle(
                at + (i * frag) as u64,
                u32::try_from(frag).unwrap_or(0),
                false,
            );
            for (k, w) in e.into_iter().enumerate() {
                bdl.write(i * 4 + k, w.to_le());
            }
        }
        if !self.stream_reset(sd) {
            self.busy[dir.slot()].store(false, Ordering::Release);
            return Err("the stream will not reset");
        }
        // One stream number per direction: the converters listen for theirs.
        let tag = match dir {
            Dir::Out => 1u8,
            Dir::In => 2u8,
        };
        let m = &*self.mmio;
        m.write32(sd + stream::SD_CBL, u32::try_from(bytes).unwrap_or(0));
        m.write16(
            sd + stream::SD_LVI,
            u16::try_from(fragments - 1).unwrap_or(0),
        );
        let b = bdl.bus_addr();
        m.write32(sd + stream::SD_BDPL, low(b));
        m.write32(sd + stream::SD_BDPU, low(b >> 32));
        // The stream number, direction bit (input streams have it set), no striping.
        m.write8(sd + stream::SD_CTL2, tag << stream::CTL2_STREAM_SHIFT);
        m.write16(sd + stream::SD_FMT, format);
        Ok(Stream {
            ctlr: Arc::clone(self),
            dir,
            sd,
            tag,
            bytes,
            _bdl: bdl,
            data: buf,
        })
    }

    /// Starts output stream 0 playing `data` (linear PCM in format `format`) round and round, in
    /// two halves, polled. `data` is a whole number of 256-byte units.
    pub(crate) fn play(self: &Arc<Self>, data: &[u8], format: u16) -> Result<Stream, &'static str> {
        if data.is_empty() || !data.len().is_multiple_of(256) {
            return Err("the buffer is not a whole number of 256-byte units");
        }
        let s = self.open_stream(Dir::Out, data.len(), 2, format)?;
        s.write(0, data);
        s.start();
        Ok(s)
    }
}

/// How a codec's driver reaches its controller, and who the codec is.
#[derive(Debug)]
pub(crate) struct Link {
    ctlr: Weak<Controller>,
    /// The codec's address.
    pub(crate) cad: u8,
    /// Vendor ID.
    pub(crate) vendor: u16,
    /// Device ID.
    pub(crate) device: u16,
}

impl Link {
    /// Sends `verb` to this codec.
    pub(crate) fn command(&self, s: &Sleepable, verb: u32) -> Option<u32> {
        self.ctlr.upgrade()?.command(s, self.cad, verb)
    }

    /// The controller, if it is still there.
    pub(crate) fn controller(&self) -> Option<Arc<Controller>> {
        self.ctlr.upgrade()
    }
}

/// `hdacN`.
pub(crate) struct Hdac {
    ctlr: Arc<Controller>,
    /// Codec addresses that came out of reset, from `STATESTS`.
    present: u16,
}

impl core::fmt::Debug for Hdac {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Hdac")
            .field("present", &self.present)
            .finish_non_exhaustive()
    }
}

impl Driver for Hdac {
    const NAME: &'static str = "hdac";
    // Multimedia, HD audio.
    const IDS: Ids = Ids::Pci(&[PciId::subclass(0x04, 0x03)]);

    fn describe(ident: &Ident) -> String {
        match ident {
            Ident::Pci(i, _, _) => {
                alloc::format!("{} HDA Controller", names::controller(i.vendor, i.device))
            }
            _ => "HDA Controller".into(),
        }
    }

    fn attach(cx: &mut AttachCx<'_>) -> Result<Self, AttachError> {
        let child = cx.bus_data_arc::<PciChild>().ok_or(AttachError::Decline)?;
        let mmio = cx.mmio_bytes(0)?;
        child.enable_memory();
        child.set_bus_master(true);
        let caps = Caps::of(mmio.read16(reg::GCAP));
        let corb_size = reg::ring_entries(mmio.read8(reg::CORBSIZE)).unwrap_or(256);
        let rirb_size = reg::ring_entries(mmio.read8(reg::RIRBSIZE)).unwrap_or(256);
        let tag = cx.dma_tag(DmaConstraints {
            addr_bits: if caps.addr64 { 64 } else { 32 },
            // The rings are 128-byte aligned (`HDA_DMA_ALIGNMENT`).
            align: 128,
            // On x86 FreeBSD maps the rings and the buffers uncacheable
            // (`HDAC_F_DMA_NOCACHE`), because the controller may mark its
            // DMA no-snoop and the snoop bits are vendor-specific. The
            // same here: each access cleans or invalidates its lines.
            coherency: if cfg!(target_arch = "x86_64") {
                Coherency::NonCoherent
            } else {
                Coherency::Coherent
            },
            ..DmaConstraints::UNLIMITED
        })?;
        let corb = tag
            .coherent::<u32>(usize::from(corb_size))
            .map_err(|_| AttachError::NoMemory)?;
        let rirb = tag
            .coherent::<u32>(usize::from(rirb_size) * 2)
            .map_err(|_| AttachError::NoMemory)?;
        let ctlr = Controller {
            mmio,
            caps,
            tag,
            busy: [
                core::sync::atomic::AtomicBool::new(false),
                core::sync::atomic::AtomicBool::new(false),
            ],
            rings: Mutex::new(
                &RING_LOCK,
                Rings {
                    corb,
                    rirb,
                    corb_size,
                    rirb_size,
                    corb_wp: 0,
                    rirb_rp: 0,
                    unsolicited: 0,
                },
            ),
        };
        // Quiesce, then bring the link up: FreeBSD resets twice, once to
        // read the capabilities and once with the rings allocated.
        ctlr.reset(true).map_err(AttachError::Device)?;
        ctlr.reset(true).map_err(AttachError::Device)?;
        let m = &*ctlr.mmio;
        let s = cx.sleepable();
        let r = ctlr.rings.lock(s);
        // The command ring.
        m.write8(reg::CORBSIZE, reg::ring_size_select(corb_size));
        let corb_pa = r.corb.bus_addr();
        m.write32(reg::CORBLBASE, low(corb_pa));
        m.write32(reg::CORBUBASE, low(corb_pa >> 32));
        m.write16(reg::CORBWP, 0);
        m.write16(reg::CORBRP, reg::CORBRP_RST);
        m.write16(reg::CORBRP, 0);
        // The response ring, with its interrupt off (`INTCTL` is zero).
        m.write8(reg::RIRBSIZE, reg::ring_size_select(rirb_size));
        let rirb_pa = r.rirb.bus_addr();
        m.write32(reg::RIRBLBASE, low(rirb_pa));
        m.write32(reg::RIRBUBASE, low(rirb_pa >> 32));
        m.write16(reg::RIRBWP, reg::RIRBWP_RST);
        m.write16(reg::RINTCNT, rirb_size / 2);
        m.write8(reg::RIRBCTL, 0);
        drop(r);
        // Start both engines, take no wake events, and read which codecs
        // came out of reset.
        m.write8(reg::CORBCTL, m.read8(reg::CORBCTL) | reg::CORBCTL_RUN);
        m.write8(reg::RIRBCTL, m.read8(reg::RIRBCTL) | reg::RIRBCTL_DMAEN);
        m.write16(reg::WAKEEN, 0);
        let present = m.read16(reg::STATESTS);
        m.write16(reg::STATESTS, present);
        m.write32(reg::GCTL, m.read32(reg::GCTL) | reg::GCTL_UNSOL);
        delay_us(1000);
        Ok(Self {
            ctlr: Arc::new(ctlr),
            present,
        })
    }

    fn start(&self, cx: &mut StartCx<'_, Self>) -> Result<(), AttachError> {
        let s = cx.sleepable();
        let mut codecs: Vec<Link> = Vec::new();
        for cad in 0..15u8 {
            if !reg::codec_present(self.present, cad) {
                continue;
            }
            let vendor =
                self.ctlr
                    .command(s, cad, verb::get_parameter(0, 0, verb::PARAM_VENDOR_ID));
            let revision =
                self.ctlr
                    .command(s, cad, verb::get_parameter(0, 0, verb::PARAM_REVISION_ID));
            let (Some(v), Some(r)) = (vendor, revision) else {
                continue;
            };
            if v == verb::INVALID && r == verb::INVALID {
                continue;
            }
            codecs.push(Link {
                ctlr: Arc::downgrade(&self.ctlr),
                cad,
                vendor: verb::vendor_of(v),
                device: verb::device_of(v),
            });
        }
        for link in codecs {
            let ident = Ident::Channel {
                class: "hdacc",
                channel: u32::from(link.cad),
            };
            cx.add_child(ident, Some(Arc::new(link) as _), Vec::<Resource>::new());
        }
        Ok(())
    }

    fn stop(&self, _: &mut StopCx<'_>, _: StopReason) {
        // Leave the link in reset (`hdac_detach`'s `hdac_reset(sc, false)`).
        let _ = self.ctlr.reset(false);
    }
}

/// The declaration for the build's driver table.
pub const HDAC: DriverDecl = DriverDecl::of::<Hdac>();
