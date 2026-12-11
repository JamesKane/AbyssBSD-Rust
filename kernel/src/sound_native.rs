// SPDX-License-Identifier: BSD-2-Clause
//! `/dev/sound`: the native face of the sound engine (docs/AUDIO.md §6). A program opens it, makes
//! its descriptor a stream with one request, maps the block the stream lives in, and then, one
//! `kevent` wait per cycle, reads the clock in the stream page, writes frames into the ring, and
//! publishes its position: no other system call moves audio. Other descriptors list the streams,
//! set their gain, and move them to other devices.
//!
//! The requests' layouts are in `sys/sound/include/abyss_sound.h`.

use alloc::boxed::Box;
use alloc::sync::Arc;

use abi::errno::Errno;
use abi::event::{EVFILT_READ, EVFILT_WRITE, Kevent, POLLIN, POLLOUT, POLLRDNORM, POLLWRNORM};
use event::{Filter, Knote, Note, Wake};
use sched::Sleepable;
use sound::native::{self, Format, Kind, SampleFormat, Spec, Stream, Target};
use sound::pcm::Waker;
use sound::ring::Memory;
use sync::SpinLock;
use vfs::CharDevice;
use vm::dma::{DmaCoherent, DmaConstraints, DmaTag};

use crate::sound::OpenState;

// ---------------------------------------------------------------------------------------------
// The requests (`_IOC` with group 'N')

const IOC_OUT: u32 = 0x4000_0000;
const IOC_IN: u32 = 0x8000_0000;
const IOC_VOID: u32 = 0x2000_0000;

const fn ioc(dir: u32, num: u32, len: u32) -> u32 {
    dir | ((len & 0x1fff) << 16) | ((b'N' as u32) << 8) | num
}

const CREATE_LEN: u32 = 48;
const GAIN_LEN: u32 = 24;
const MOVE_LEN: u32 = 16;
const ENTRY_LEN: usize = 80;
const LIST_MAX: usize = 16;
const LIST_LEN: u32 = 8 + 80 * 16;

const SNDIOC_CREATE: u32 = ioc(IOC_IN | IOC_OUT, 1, CREATE_LEN);
const SNDIOC_START: u32 = ioc(IOC_VOID, 2, 0);
const SNDIOC_STOP: u32 = ioc(IOC_VOID, 3, 0);
const SNDIOC_DRAIN: u32 = ioc(IOC_VOID, 4, 0);
const SNDIOC_SET_GAIN: u32 = ioc(IOC_IN, 5, GAIN_LEN);
const SNDIOC_MOVE: u32 = ioc(IOC_IN, 6, MOVE_LEN);
const SNDIOC_LIST: u32 = ioc(IOC_IN | IOC_OUT, 7, LIST_LEN);

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut w = [0u8; 8];
    w.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(w)
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

// ---------------------------------------------------------------------------------------------
// The stream's memory

/// A block of contiguous pages: what a program maps and the engine writes.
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

fn block(bytes: usize) -> Result<Arc<dyn Memory>, Errno> {
    let tag = DmaTag::new(
        &crate::mm::dma::KERNEL_DMA,
        DmaConstraints::UNLIMITED,
        crate::mm::dma::top_of_ram(),
    );
    let m = tag.coherent::<u8>(bytes).map_err(|_| Errno::ENOMEM)?;
    let mem = PageMemory(m);
    mem.zero(0, bytes);
    Ok(Arc::new(mem))
}

// ---------------------------------------------------------------------------------------------
// The open files

/// One open of `/dev/sound`: a control descriptor until a request makes it a stream.
struct SoundOpen {
    state: Arc<OpenState>,
    bound: SpinLock<Option<Bound>>,
}

struct Bound {
    stream: Arc<Stream>,
    /// The mapping's object, made once so every `mmap` of the block shares it.
    object: Option<Arc<vm::object::Object>>,
}

/// Who a caller is, for what it may do to others' streams.
fn identity(s: &Sleepable) -> u64 {
    let c = crate::fs::cred(s);
    (u64::from(c.jail_id().max(0).cast_unsigned()) << 32) | u64::from(c.uid)
}

/// Whether the caller may change `stream` (`own` is its own): its own always; another's from the
/// same user in the same jail, or with the privilege the desktop's settings helper runs with
/// (never across jails, except from the parent).
fn may_control(s: &Sleepable, own: bool, stream: &Stream) -> Result<(), Errno> {
    if own {
        return Ok(());
    }
    let me = identity(s);
    let owner = stream.owner();
    if me == owner {
        return Ok(());
    }
    let (my_jail, their_jail) = (me >> 32, owner >> 32);
    let privileged = crate::fs::priv_check(crate::cred::Priv::Driver).is_ok();
    if privileged && (my_jail == 0 || my_jail == their_jail) {
        Ok(())
    } else {
        Err(Errno::EPERM)
    }
}

struct SoundNode;

impl CharDevice for SoundNode {
    fn instance_open(
        &self,
        s: &Sleepable,
        _nonblock: bool,
        _read: bool,
        _write: bool,
    ) -> Result<Option<Arc<dyn CharDevice>>, Errno> {
        let _ = s;
        Ok(Some(Arc::new(SoundOpen {
            state: Arc::new(OpenState::new()),
            bound: SpinLock::new(None),
        })))
    }

    fn ioctl(&self, _s: &Sleepable, _req: u32, _arg: &mut [u8]) -> Result<(), Errno> {
        Err(Errno::ENOTTY)
    }
}

impl Drop for SoundOpen {
    fn drop(&mut self) {
        if let Some(b) = self.bound.lock().take() {
            if b.object.is_some() {
                // The pages a program mapped stay: the mapping holds raw frames, not the memory,
                // so the memory is kept for good rather than freed under it.
                core::mem::forget(Arc::clone(b.stream.memory()));
            }
            b.stream.close();
        }
        self.state.notify.drain();
    }
}

impl SoundOpen {
    fn stream(&self) -> Result<Arc<Stream>, Errno> {
        self.bound
            .lock()
            .as_ref()
            .map(|b| Arc::clone(&b.stream))
            .ok_or(Errno::EBADF)
    }

    /// The stream a request names: id 0 is this descriptor's own.
    fn target_of(&self, id: u64) -> Result<(Arc<Stream>, bool), Errno> {
        if id == 0 {
            return Ok((self.stream()?, true));
        }
        let st = native::find(id).ok_or(Errno::ESRCH)?;
        let own = self
            .bound
            .lock()
            .as_ref()
            .is_some_and(|b| b.stream.id() == id);
        Ok((st, own))
    }

    fn create(&self, s: &Sleepable, arg: &mut [u8]) -> Result<(), Errno> {
        if self.bound.lock().is_some() {
            return Err(Errno::EBUSY);
        }
        if arg.len() < CREATE_LEN as usize
            || arg[CREATE_LEN as usize..].iter().any(|b| *b != 0)
            || u32_at(arg, 28) != 0
        {
            return Err(Errno::EINVAL);
        }
        let kind = match u32_at(arg, 0) {
            0 => Kind::Play,
            1 => Kind::Capture,
            2 => Kind::Tap,
            _ => return Err(Errno::EINVAL),
        };
        if kind == Kind::Tap {
            // What every program plays, as the mix: explicit privilege.
            crate::fs::priv_check(crate::cred::Priv::Driver)?;
        }
        let target = match u32_at(arg, 4) as i32 {
            -1 => Target::Default,
            u => Target::Unit(u32::try_from(u).map_err(|_| Errno::EINVAL)?),
        };
        let sample = SampleFormat::from_afmt(u32_at(arg, 8)).ok_or(Errno::EINVAL)?;
        let channels = u8::try_from(u32_at(arg, 12)).map_err(|_| Errno::EINVAL)?;
        let spec = Spec {
            kind,
            target,
            format: Format::new(sample, channels),
            rate: u32_at(arg, 16),
            ring_frames: u32_at(arg, 20) as usize,
            period_frames: u32_at(arg, 24) as usize,
        };
        let bytes = spec.block_bytes();
        let mem = block(bytes)?;
        let stream = native::create(
            spec,
            mem,
            Arc::clone(&self.state) as Arc<dyn Waker>,
            identity(s),
        )?;
        put64(arg, 32, stream.id());
        put64(arg, 40, bytes as u64);
        *self.bound.lock() = Some(Bound {
            stream,
            object: None,
        });
        Ok(())
    }

    fn list(&self, arg: &mut [u8]) -> Result<(), Errno> {
        if arg.len() < LIST_LEN as usize {
            return Err(Errno::EINVAL);
        }
        arg.fill(0);
        let mut n = 0usize;
        for st in native::all().into_iter().take(LIST_MAX) {
            let at = 8 + n * ENTRY_LEN;
            let sp = st.spec();
            put64(arg, at, st.id());
            put64(arg, at + 8, st.owner());
            put32(
                arg,
                at + 16,
                match sp.kind {
                    Kind::Play => 0,
                    Kind::Capture => 1,
                    Kind::Tap => 2,
                },
            );
            let unit = st.device().map_or(-1, |p| p.config().unit as i32);
            put32(arg, at + 20, unit.cast_unsigned());
            let tgt = match st.target() {
                Target::Default => -1,
                Target::Unit(u) => u as i32,
            };
            put32(arg, at + 24, tgt.cast_unsigned());
            put32(arg, at + 28, sp.rate);
            put32(arg, at + 32, u32::from(sp.format.channels));
            put32(arg, at + 36, sp.format.sample.afmt());
            put32(arg, at + 40, u32::from(st.running()));
            let (l, r) = st.gain();
            put32(arg, at + 44, u32::from(l));
            put32(arg, at + 48, u32::from(r));
            put32(arg, at + 52, 0);
            put64(arg, at + 56, st.position());
            let (u, o) = st.counts();
            put64(arg, at + 64, u);
            put64(arg, at + 72, o);
            n += 1;
        }
        put32(arg, 0, u32::try_from(n).unwrap_or(0));
        Ok(())
    }
}

impl CharDevice for SoundOpen {
    fn ioctl_file(
        &self,
        s: &Sleepable,
        req: u32,
        arg: &mut [u8],
        _fflag: u32,
    ) -> Result<usize, Errno> {
        match req {
            SNDIOC_CREATE => self.create(s, arg)?,
            SNDIOC_START => self.stream()?.start(),
            SNDIOC_STOP => self.stream()?.stop(),
            SNDIOC_DRAIN => {
                let st = self.stream()?;
                self.state
                    .queue
                    .wait_until_interruptible(s, || st.drained())
                    .map_err(|_| Errno::EINTR)?;
            }
            SNDIOC_SET_GAIN => {
                if arg.len() < GAIN_LEN as usize {
                    return Err(Errno::EINVAL);
                }
                let (st, own) = self.target_of(u64_at(arg, 0))?;
                may_control(s, own, &st)?;
                st.set_gain(
                    u32_at(arg, 8).min(100) as u8,
                    u32_at(arg, 12).min(100) as u8,
                    u32_at(arg, 16) != 0,
                );
            }
            SNDIOC_MOVE => {
                if arg.len() < MOVE_LEN as usize {
                    return Err(Errno::EINVAL);
                }
                let (st, own) = self.target_of(u64_at(arg, 0))?;
                may_control(s, own, &st)?;
                let target = match u32_at(arg, 8) as i32 {
                    -1 => Target::Default,
                    u => Target::Unit(u32::try_from(u).map_err(|_| Errno::EINVAL)?),
                };
                st.move_target(target)?;
            }
            SNDIOC_LIST => self.list(arg)?,
            _ => return Err(Errno::ENOTTY),
        }
        Ok(0)
    }

    fn mmap(&self, page: u64, pages: u64) -> Result<Arc<vm::object::Object>, Errno> {
        let mut g = self.bound.lock();
        let b = g.as_mut().ok_or(Errno::EBADF)?;
        let total = page.checked_add(pages).ok_or(Errno::EINVAL)?;
        if total.checked_mul(4096).ok_or(Errno::EINVAL)? > b.stream.memory().len() as u64 {
            return Err(Errno::EINVAL);
        }
        if let Some(o) = &b.object {
            return Ok(Arc::clone(o));
        }
        let pa = b.stream.memory().physical().ok_or(Errno::ENODEV)?;
        let all = (b.stream.memory().len() / 4096) as u64;
        let o = vm::object::Object::device(
            crate::mm::space::page_ops(),
            vm::Pfn(pa >> 12),
            all,
            vm::object::MemAttr::WriteBack,
        );
        b.object = Some(Arc::clone(&o));
        Ok(o)
    }

    fn poll(&self, events: i16, w: Option<&Arc<dyn Wake>>) -> i16 {
        if let Some(w) = w {
            self.state.notify.record(w);
        }
        let ready = self
            .stream()
            .map(|st| st.service_frames() >= st.spec().period_frames)
            .unwrap_or(false);
        if ready {
            events & (POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM)
        } else {
            0
        }
    }

    fn kqfilter(&self, kev: &Kevent) -> Result<Box<dyn Filter>, Errno> {
        if kev.filter != EVFILT_READ && kev.filter != EVFILT_WRITE {
            return Err(Errno::EINVAL);
        }
        Ok(Box::new(CycleFilter {
            stream: self.stream()?,
            state: Arc::clone(&self.state),
        }))
    }
}

/// `EVFILT_READ` and `EVFILT_WRITE` on a stream: ready when the program has a period of frames
/// to move, which the engine's cycle makes so once per period.
struct CycleFilter {
    stream: Arc<Stream>,
    state: Arc<OpenState>,
}

impl Filter for CycleFilter {
    fn attach(&self, kn: &Arc<Knote>) -> Result<(), Errno> {
        self.state.notify.add(kn);
        Ok(())
    }

    fn detach(&self, kn: &Knote) {
        self.state.notify.remove(kn);
    }

    fn event(&self, _kn: &Knote, note: &mut Note, _hint: u64) -> bool {
        let n = self.stream.service_frames();
        note.kev.data = i64::try_from(n).unwrap_or(i64::MAX);
        n >= self.stream.spec().period_frames
    }

    fn fork(&self, _kn: &Knote) -> Option<Box<dyn Filter>> {
        Some(Box::new(Self {
            stream: Arc::clone(&self.stream),
            state: Arc::clone(&self.state),
        }))
    }
}

/// Makes `/dev/sound` (anyone may play) and gives the engine its clock.
pub(crate) fn make_dev() {
    native::set_clock(crate::time::now_ns);
    crate::fs::devfs::add(b"sound", 0o666, 0, 0, Arc::new(SoundNode));
}
