// SPDX-License-Identifier: BSD-2-Clause
//! `sound(4)`'s face: `/dev/dspN`, `/dev/mixerN`, and `/dev/sndstat`, the `hw.snd` and `dev.pcm.N`
//! sysctls, and the events a device's coming and going make. The engine behind them is
//! `sys/sound`; the device is a driver (`snd_dummy`, say) that registers a [`sound::Pcm`] with it.
//!
//! Behavior reference: sys/dev/sound/pcm/dsp.c, mixer.c, sndstat.c, sound.c; the recorded results
//! in tests/corpus/freebsd/sound/.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use abi::errno::Errno;
use abi::event::{EVFILT_READ, EVFILT_WRITE, Kevent, POLLIN, POLLOUT, POLLRDNORM, POLLWRNORM};
use abi::sndstat as st;
use event::{Filter, Knote, Note, Notify, Wake};
use sched::{Sleepable, WaitQueue};
use sound::dsp::Dsp;
use sound::ioctl::{self, Outcome};
use sound::pcm::{Pcm, Waker};
use sound::registry::{self, Observer};
use sync::SpinLock;
use sysctl::{Number, Value};
use vfs::{CharDevice, Uio};

/// `FWRITE`.
const FWRITE: u32 = 2;

// ---------------------------------------------------------------------------------------------
// Open files

/// What waits on one open `/dev/dsp`.
pub(crate) struct OpenState {
    pub(crate) queue: WaitQueue,
    pub(crate) notify: Notify,
}

impl OpenState {
    pub(crate) fn new() -> Self {
        Self {
            queue: WaitQueue::new(),
            notify: Notify::new(),
        }
    }
}

impl Waker for OpenState {
    fn wake(&self) {
        self.queue.wake_all();
        self.notify.notify(0);
    }
}

/// `/dev/dspN`: opens make an instance each.
struct DspNode {
    pcm: Arc<Pcm>,
}

/// One open of a `/dev/dsp`.
struct DspOpen {
    dsp: Arc<Dsp>,
    state: Arc<OpenState>,
}

impl Drop for DspOpen {
    fn drop(&mut self) {
        self.dsp.close();
        self.state.notify.drain();
    }
}

impl DspOpen {
    /// The device is still there: after `kldunload`, a program holding it open gets `ENXIO`.
    fn alive(&self) -> Result<(), Errno> {
        match registry::unit(self.dsp.pcm().config().unit) {
            Some(p) if Arc::ptr_eq(&p, self.dsp.pcm()) => Ok(()),
            _ => Err(Errno::ENXIO),
        }
    }
}

impl CharDevice for DspNode {
    fn instance_open(
        &self,
        _s: &Sleepable,
        _nonblock: bool,
        read: bool,
        write: bool,
    ) -> Result<Option<Arc<dyn CharDevice>>, Errno> {
        match registry::unit(self.pcm.config().unit) {
            Some(p) if Arc::ptr_eq(&p, &self.pcm) => {}
            _ => return Err(Errno::ENXIO),
        }
        let state = Arc::new(OpenState {
            queue: WaitQueue::new(),
            notify: Notify::new(),
        });
        let dsp = self
            .pcm
            .open(read, write, Arc::clone(&state) as Arc<dyn Waker>);
        Ok(Some(Arc::new(DspOpen { dsp, state })))
    }

    fn ioctl(&self, _s: &Sleepable, _req: u32, _arg: &mut [u8]) -> Result<(), Errno> {
        Err(Errno::ENOTTY)
    }
}

impl CharDevice for DspOpen {
    fn write(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        _offset: u64,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        self.alive()?;
        let nonblock = nonblock || self.dsp.nonblock();
        let mut buf = alloc::vec![0u8; uio.resid().min(16384)];
        let mut total = 0usize;
        while uio.resid() > 0 {
            let want = buf.len().min(uio.resid());
            let n = uio.copy_in(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            let mut off = 0;
            while off < n {
                let k = self.dsp.write(&buf[off..n])?;
                if k > 0 {
                    off += k;
                    continue;
                }
                if nonblock {
                    total += off;
                    return if total > 0 {
                        Ok(total)
                    } else {
                        Err(Errno::EAGAIN)
                    };
                }
                if self
                    .state
                    .queue
                    .wait_until_interruptible(s, || self.dsp.writable() || self.alive().is_err())
                    .is_err()
                {
                    total += off;
                    return if total > 0 {
                        Ok(total)
                    } else {
                        Err(Errno::EINTR)
                    };
                }
                self.alive()?;
            }
            total += n;
        }
        Ok(total)
    }

    fn read(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        _offset: u64,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        self.alive()?;
        let nonblock = nonblock || self.dsp.nonblock();
        let mut buf = alloc::vec![0u8; uio.resid().min(16384)];
        loop {
            let n = self.dsp.read(&mut buf)?;
            if n > 0 {
                return uio.copy_out(&buf[..n]);
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            if self
                .state
                .queue
                .wait_until_interruptible(s, || self.dsp.readable() || self.alive().is_err())
                .is_err()
            {
                return Err(Errno::EINTR);
            }
            self.alive()?;
        }
    }

    fn ioctl_file(
        &self,
        s: &Sleepable,
        req: u32,
        arg: &mut [u8],
        _fflag: u32,
    ) -> Result<usize, Errno> {
        self.alive()?;
        match ioctl::dsp_node(&self.dsp, req, arg)? {
            Outcome::Done => {}
            Outcome::Sync => {
                self.dsp.kick();
                let r = self
                    .state
                    .queue
                    .wait_until_interruptible(s, || self.dsp.drained() || self.alive().is_err());
                self.dsp.sync_done();
                r.map_err(|_| Errno::EINTR)?;
            }
        }
        Ok(0)
    }

    fn mmap(&self, page: u64, pages: u64) -> Result<Arc<vm::object::Object>, Errno> {
        self.alive()?;
        let bytes = page
            .checked_add(pages)
            .and_then(|p| p.checked_mul(4096))
            .and_then(|b| usize::try_from(b).ok())
            .ok_or(Errno::EINVAL)?;
        let (mem, _) = self.dsp.map(bytes)?;
        let pa = mem.physical().ok_or(Errno::ENODEV)?;
        // The mapping holds frames, not the memory: keep the memory for good, so closing the
        // device cannot free pages a program still has mapped.
        core::mem::forget(Arc::clone(&mem));
        Ok(vm::object::Object::device(
            crate::mm::space::page_ops(),
            vm::Pfn(pa >> 12),
            page + pages,
            vm::object::MemAttr::WriteBack,
        ))
    }

    fn poll(&self, events: i16, w: Option<&Arc<dyn Wake>>) -> i16 {
        if let Some(w) = w {
            self.state.notify.record(w);
        }
        let mut r = 0;
        if events & (POLLIN | POLLRDNORM) != 0 && self.dsp.readable() {
            r |= events & (POLLIN | POLLRDNORM);
        }
        if events & (POLLOUT | POLLWRNORM) != 0 && self.dsp.writable() {
            r |= events & (POLLOUT | POLLWRNORM);
        }
        r
    }

    fn kqfilter(&self, kev: &Kevent) -> Result<Box<dyn Filter>, Errno> {
        let write = match kev.filter {
            EVFILT_READ => false,
            EVFILT_WRITE => true,
            _ => return Err(Errno::EINVAL),
        };
        Ok(Box::new(DspFilter {
            dsp: Arc::clone(&self.dsp),
            state: Arc::clone(&self.state),
            write,
        }))
    }
}

/// `EVFILT_READ` and `EVFILT_WRITE` on a `/dev/dsp`.
struct DspFilter {
    dsp: Arc<Dsp>,
    state: Arc<OpenState>,
    write: bool,
}

impl Filter for DspFilter {
    fn attach(&self, kn: &Arc<Knote>) -> Result<(), Errno> {
        self.state.notify.add(kn);
        Ok(())
    }

    fn detach(&self, kn: &Knote) {
        self.state.notify.remove(kn);
    }

    fn event(&self, _kn: &Knote, note: &mut Note, _hint: u64) -> bool {
        let n = if self.write {
            self.dsp.writable_bytes()
        } else {
            self.dsp.readable_bytes()
        };
        // The data is the bytes ready to read, or the room to write, as FreeBSD's filter reports.
        note.kev.data = n.map_or(0, |n| i64::try_from(n).unwrap_or(i64::MAX));
        n.is_some()
    }

    fn fork(&self, _kn: &Knote) -> Option<Box<dyn Filter>> {
        Some(Box::new(Self {
            dsp: Arc::clone(&self.dsp),
            state: Arc::clone(&self.state),
            write: self.write,
        }))
    }
}

// ---------------------------------------------------------------------------------------------
// The mixer and the other nodes

/// `/dev/mixerN`.
struct MixerNode {
    pcm: Arc<Pcm>,
}

impl CharDevice for MixerNode {
    fn ioctl_file(
        &self,
        _s: &Sleepable,
        req: u32,
        arg: &mut [u8],
        _fflag: u32,
    ) -> Result<usize, Errno> {
        match registry::unit(self.pcm.config().unit) {
            Some(p) if Arc::ptr_eq(&p, &self.pcm) => {}
            _ => return Err(Errno::ENXIO),
        }
        ioctl::mixer_node(&self.pcm, req, arg).map(|()| 0)
    }
}

/// `/dev/midiN.M`: there is no sequencer behind it.
struct MidiNode;

impl CharDevice for MidiNode {}

// ---------------------------------------------------------------------------------------------
// /dev/sndstat

/// Devices programs added (`SNDSTIOC_ADD_USER_DEVS`), by the open that added them.
static USER_DEVS: SpinLock<Vec<(u64, nv::NvList)>> = SpinLock::new(Vec::new());
static NEXT_OPEN: AtomicU64 = AtomicU64::new(1);

/// `/dev/sndstat`.
struct Sndstat;

/// One open of it: what it added goes with it.
struct SndstatOpen {
    id: u64,
    /// What `read` gives: made when it opened, as FreeBSD's `sbuf` is; a refresh empties it.
    text: SpinLock<String>,
}

impl Drop for SndstatOpen {
    fn drop(&mut self) {
        let id = self.id;
        USER_DEVS.lock().retain(|(o, _)| *o != id);
    }
}

/// What `cat /dev/sndstat` shows.
fn text() -> String {
    use core::fmt::Write;
    let devs = registry::all();
    let mut out = String::new();
    if devs.is_empty() {
        out.push_str("No devices installed.\n");
    } else {
        out.push_str("Installed devices:\n");
        let default = registry::default_unit();
        for p in &devs {
            let c = p.config();
            let _ = write!(out, "{}: <{}>", p.nameunit(), c.desc);
            let play = true;
            let rec = true;
            let mode = match (play, rec) {
                (true, true) => "play/rec",
                (true, false) => "play",
                _ => "rec",
            };
            let _ = write!(out, " ({mode})");
            if i64::from(default) == i64::from(c.unit) {
                out.push_str(" default");
            }
            out.push('\n');
        }
    }
    let user = USER_DEVS.lock();
    if user.is_empty() {
        out.push_str("No devices installed from userspace.\n");
    } else {
        out.push_str("Installed devices from userspace:\n");
        for (_, d) in user.iter() {
            let n = |k: &str| d.get_number(k).unwrap_or(0) != 0;
            let mode = match (n(st::SNDST_DSPS_PCHAN), n(st::SNDST_DSPS_RCHAN)) {
                (true, true) => "play/rec",
                (true, false) => "play",
                (false, true) => "rec",
                (false, false) => "",
            };
            let _ = writeln!(
                out,
                "{}: <{}> ({mode})",
                d.get_string(st::SNDST_DSPS_NAMEUNIT).unwrap_or(""),
                d.get_string(st::SNDST_DSPS_DESC).unwrap_or("")
            );
        }
    }
    out
}

impl CharDevice for Sndstat {
    fn instance_open(
        &self,
        _s: &Sleepable,
        _nonblock: bool,
        _read: bool,
        _write: bool,
    ) -> Result<Option<Arc<dyn CharDevice>>, Errno> {
        Ok(Some(Arc::new(SndstatOpen {
            id: NEXT_OPEN.fetch_add(1, Ordering::Relaxed),
            text: SpinLock::new(text()),
        })))
    }
}

fn num(l: &mut nv::NvList, name: &str, v: u64) {
    l.add(name, nv::Value::Number(v));
}

fn string(l: &mut nv::NvList, name: &str, v: &str) {
    l.add(name, nv::Value::String(v.into()));
}

fn boolean(l: &mut nv::NvList, name: &str, v: bool) {
    l.add(name, nv::Value::Bool(v));
}

/// The `info_play` and `info_rec` lists.
fn info(p: &Pcm) -> nv::NvList {
    let hw = &p.config().hw;
    let mut l = nv::NvList::new();
    num(&mut l, st::SNDST_DSPS_INFO_MIN_RATE, u64::from(hw.min_rate));
    num(&mut l, st::SNDST_DSPS_INFO_MAX_RATE, u64::from(hw.max_rate));
    num(&mut l, st::SNDST_DSPS_INFO_FORMATS, u64::from(hw.formats));
    num(
        &mut l,
        st::SNDST_DSPS_INFO_MIN_CHN,
        u64::from(hw.min_channels),
    );
    num(
        &mut l,
        st::SNDST_DSPS_INFO_MAX_CHN,
        u64::from(hw.max_channels),
    );
    l
}

/// One hardware channel's `channel_info` entry.
fn channel(p: &Pcm, play: bool) -> nv::NvList {
    let c = p.config();
    let fmt = u64::from(c.mix_format.sample.afmt() | (u32::from(c.mix_format.channels) << 20));
    let rate = u64::from(c.mix_rate);
    let mut l = nv::NvList::new();
    string(
        &mut l,
        "name",
        &alloc::format!("dsp{}.{}.0", c.unit, if play { "play" } else { "record" }),
    );
    string(&mut l, "parentchan", "");
    num(&mut l, "unit", if play { 0 } else { 1 });
    num(&mut l, "caps", if play { 0x23200 } else { 0x13200 });
    num(&mut l, "latency", 2);
    num(&mut l, "rate", rate);
    num(&mut l, "format", fmt);
    num(&mut l, "pid", u64::MAX);
    string(&mut l, "comm", "<UNUSED>");
    for k in ["interrupts", "feedcount", "xruns"] {
        num(&mut l, k, 0);
    }
    num(&mut l, "left_volume", 45);
    num(&mut l, "right_volume", 45);
    num(&mut l, "hwbuf_format", fmt);
    num(&mut l, "hwbuf_rate", rate);
    let (size, blksz) = c.hw_buffer;
    num(&mut l, "hwbuf_size", u64::from(size));
    num(&mut l, "hwbuf_blksz", u64::from(blksz));
    num(&mut l, "hwbuf_blkcnt", u64::from(size / blksz.max(1)));
    num(&mut l, "hwbuf_free", u64::from(size));
    num(&mut l, "hwbuf_ready", 0);
    num(&mut l, "swbuf_format", fmt);
    num(&mut l, "swbuf_rate", rate);
    let (size, blk, cnt) = if play {
        (8192, 1024, 8)
    } else {
        (32768, 256, 128)
    };
    num(&mut l, "swbuf_size", size);
    num(&mut l, "swbuf_blksz", blk);
    num(&mut l, "swbuf_blkcnt", cnt);
    num(&mut l, "swbuf_free", size);
    num(&mut l, "swbuf_ready", 0);
    let f = alloc::format!("s16le:{}.0", c.mix_format.channels);
    let chain = if play {
        alloc::format!("[vchans -> feeder_root({f}) -> feeder_volume({f}) -> hardware]")
    } else {
        alloc::format!("[hardware -> feeder_root({f}) -> feeder_volume({f}) -> vchans]")
    };
    string(&mut l, "feederchain", &chain);
    l
}

/// One device's `dsps` entry.
fn dsps_entry(p: &Pcm) -> nv::NvList {
    let c = p.config();
    let mut d = nv::NvList::new();
    boolean(&mut d, st::SNDST_DSPS_FROM_USER, false);
    string(&mut d, st::SNDST_DSPS_NAMEUNIT, &p.nameunit());
    string(
        &mut d,
        st::SNDST_DSPS_DEVNODE,
        &alloc::format!("dsp{}", c.unit),
    );
    string(&mut d, st::SNDST_DSPS_DESC, &c.desc);
    num(&mut d, st::SNDST_DSPS_PCHAN, 1);
    num(&mut d, st::SNDST_DSPS_RCHAN, 1);
    let hw = &c.hw;
    for (dir, k) in [
        ("p", st::SNDST_DSPS_INFO_PLAY),
        ("r", st::SNDST_DSPS_INFO_REC),
    ] {
        num(
            &mut d,
            &alloc::format!("{dir}minrate"),
            u64::from(hw.min_rate),
        );
        num(
            &mut d,
            &alloc::format!("{dir}maxrate"),
            u64::from(hw.max_rate),
        );
        num(&mut d, &alloc::format!("{dir}fmts"), u64::from(hw.formats));
        d.add(k, nv::Value::List(info(p)));
    }
    let set = p.settings.lock().clone();
    let fmt = u64::from(c.mix_format.sample.afmt() | (u32::from(c.mix_format.channels) << 20));
    let mut pi = nv::NvList::new();
    num(&mut pi, st::SNDST_DSPS_SOUND4_UNIT, u64::from(c.unit));
    string(&mut pi, st::SNDST_DSPS_SOUND4_STATUS, &c.status);
    boolean(&mut pi, st::SNDST_DSPS_SOUND4_BITPERFECT, set.bitperfect);
    for (d, v) in [("p", set.play_vchans), ("r", set.rec_vchans)] {
        boolean(&mut pi, &alloc::format!("{d}vchan"), v > 0);
        num(
            &mut pi,
            &alloc::format!("{d}vchanrate"),
            u64::from(c.mix_rate),
        );
        num(&mut pi, &alloc::format!("{d}vchanformat"), fmt);
    }
    pi.add(
        st::SNDST_DSPS_SOUND4_CHAN_INFO,
        nv::Value::Lists(alloc::vec![channel(p, true), channel(p, false)]),
    );
    d.add(st::SNDST_DSPS_PROVIDER_INFO, nv::Value::List(pi));
    string(
        &mut d,
        st::SNDST_DSPS_PROVIDER,
        st::SNDST_DSPS_SOUND4_PROVIDER,
    );
    d
}

/// What `SNDSTIOC_GET_DEVS` returns.
fn devs() -> Vec<u8> {
    let mut all: Vec<nv::NvList> = registry::all().iter().map(|p| dsps_entry(p)).collect();
    all.extend(USER_DEVS.lock().iter().map(|(_, l)| l.clone()));
    let mut top = nv::NvList::new();
    if !all.is_empty() {
        top.add(st::SNDST_DSPS, nv::Value::Lists(all));
    }
    top.pack()
}

/// A device a program added, checked as FreeBSD's `sndstat_dsp_nvlist_is_sane` and
/// `sndstat_dsp_unpack_nvlist` do, and laid out as `sndstat` lists it.
fn user_dev(l: &nv::NvList) -> Result<nv::NvList, Errno> {
    let text = |k: &str| {
        l.get_string(k)
            .filter(|v| v.len() < 64)
            .ok_or(Errno::EINVAL)
    };
    let devnode = text(st::SNDST_DSPS_DEVNODE)?;
    let nameunit = text(st::SNDST_DSPS_NAMEUNIT).unwrap_or(devnode);
    let desc = text(st::SNDST_DSPS_DESC)?;
    let pchan = l.get_number(st::SNDST_DSPS_PCHAN).ok_or(Errno::EINVAL)?;
    let rchan = l.get_number(st::SNDST_DSPS_RCHAN).ok_or(Errno::EINVAL)?;
    let mut out = nv::NvList::new();
    boolean(&mut out, st::SNDST_DSPS_FROM_USER, true);
    num(&mut out, st::SNDST_DSPS_PCHAN, pchan);
    num(&mut out, st::SNDST_DSPS_RCHAN, rchan);
    string(&mut out, st::SNDST_DSPS_NAMEUNIT, nameunit);
    string(&mut out, st::SNDST_DSPS_DEVNODE, devnode);
    string(&mut out, st::SNDST_DSPS_DESC, desc);
    for (n, dir, key) in [
        (pchan, "p", st::SNDST_DSPS_INFO_PLAY),
        (rchan, "r", st::SNDST_DSPS_INFO_REC),
    ] {
        if n == 0 {
            continue;
        }
        let v = if let Some(i) = l.get_list(key) {
            let g = |k: &str| i.get_number(k).unwrap_or(0);
            [
                g(st::SNDST_DSPS_INFO_MIN_RATE),
                g(st::SNDST_DSPS_INFO_MAX_RATE),
                g(st::SNDST_DSPS_INFO_FORMATS),
                g(st::SNDST_DSPS_INFO_MIN_CHN),
                g(st::SNDST_DSPS_INFO_MAX_CHN),
            ]
        } else {
            let g = |k: &str| {
                l.get_number(&alloc::format!("{dir}{k}"))
                    .ok_or(Errno::EINVAL)
            };
            [g("minrate")?, g("maxrate")?, g("fmts")?, 0, 0]
        };
        num(&mut out, &alloc::format!("{dir}minrate"), v[0]);
        num(&mut out, &alloc::format!("{dir}maxrate"), v[1]);
        num(&mut out, &alloc::format!("{dir}fmts"), v[2]);
        let mut i = nv::NvList::new();
        num(&mut i, st::SNDST_DSPS_INFO_MIN_RATE, v[0]);
        num(&mut i, st::SNDST_DSPS_INFO_MAX_RATE, v[1]);
        num(&mut i, st::SNDST_DSPS_INFO_FORMATS, v[2]);
        num(&mut i, st::SNDST_DSPS_INFO_MIN_CHN, v[3]);
        num(&mut i, st::SNDST_DSPS_INFO_MAX_CHN, v[4]);
        out.add(key, nv::Value::List(i));
    }
    let provider = l.get_string(st::SNDST_DSPS_PROVIDER).unwrap_or("");
    string(&mut out, st::SNDST_DSPS_PROVIDER, provider);
    if !provider.is_empty()
        && let Some(p) = l.get_list(st::SNDST_DSPS_PROVIDER_INFO)
    {
        out.add(st::SNDST_DSPS_PROVIDER_INFO, nv::Value::List(p.clone()));
    }
    Ok(out)
}

impl CharDevice for SndstatOpen {
    fn read(
        &self,
        _s: &Sleepable,
        uio: &mut dyn Uio,
        offset: u64,
        _nonblock: bool,
    ) -> Result<usize, Errno> {
        let t = self.text.lock().clone();
        let off = usize::try_from(offset).unwrap_or(usize::MAX);
        match t.as_bytes().get(off..) {
            Some(rest) if !rest.is_empty() => uio.copy_out(rest),
            _ => Ok(0),
        }
    }

    fn ioctl_file(
        &self,
        _s: &Sleepable,
        req: u32,
        arg: &mut [u8],
        fflag: u32,
    ) -> Result<usize, Errno> {
        let field = |arg: &[u8]| -> Result<(usize, u64), Errno> {
            let n = arg.get(..8).ok_or(Errno::EFAULT)?;
            let b = arg.get(8..16).ok_or(Errno::EFAULT)?;
            Ok((
                usize::from_ne_bytes(n.try_into().map_err(|_| Errno::EFAULT)?),
                u64::from_ne_bytes(b.try_into().map_err(|_| Errno::EFAULT)?),
            ))
        };
        match req {
            st::SNDSTIOC_REFRESH_DEVS => {
                self.text.lock().clear();
                Ok(0)
            }
            st::SNDSTIOC_GET_DEVS => {
                let (nbytes, buf) = field(arg)?;
                let packed = devs();
                if buf != 0 && nbytes >= packed.len() {
                    crate::uaccess::copy_out(buf, &packed).map_err(|_| Errno::EFAULT)?;
                }
                arg[..8].copy_from_slice(&packed.len().to_ne_bytes());
                Ok(0)
            }
            st::SNDSTIOC_ADD_USER_DEVS => {
                if fflag & FWRITE == 0 {
                    return Err(Errno::EPERM);
                }
                let (nbytes, buf) = field(arg)?;
                if nbytes > st::SNDST_UNVLBUF_MAX {
                    return Err(Errno::ENOMEM);
                }
                if nbytes == 0 {
                    return Err(Errno::EINVAL);
                }
                let mut raw = alloc::vec![0u8; nbytes];
                crate::uaccess::copy_in(&mut raw, buf).map_err(|_| Errno::EFAULT)?;
                let list = nv::NvList::unpack(&raw).map_err(|_| Errno::EINVAL)?;
                let mut add = Vec::new();
                let dsps = list.get_lists(st::SNDST_DSPS).ok_or(Errno::EINVAL)?;
                for d in dsps {
                    add.push(user_dev(d)?);
                }
                let mut u = USER_DEVS.lock();
                for d in add {
                    u.push((self.id, d));
                }
                Ok(0)
            }
            st::SNDSTIOC_FLUSH_USER_DEVS => {
                if fflag & FWRITE == 0 {
                    return Err(Errno::EPERM);
                }
                let id = self.id;
                USER_DEVS.lock().retain(|(o, _)| *o != id);
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Devices coming and going

struct Faces;

static FACES: Faces = Faces;

fn dsp_path(unit: u32) -> String {
    alloc::format!("dsp{unit}")
}

fn mixer_path(unit: u32) -> String {
    alloc::format!("mixer{unit}")
}

impl Observer for Faces {
    fn added(&self, s: &Sleepable, p: &Arc<Pcm>) {
        let c = p.config();
        let m = bus::manager();
        vfs::devices::make_dev(
            dsp_path(c.unit).as_bytes(),
            0o666,
            0,
            0,
            Arc::new(DspNode { pcm: Arc::clone(p) }),
        );
        vfs::devices::make_dev(
            mixer_path(c.unit).as_bytes(),
            0o666,
            0,
            0,
            Arc::new(MixerNode { pcm: Arc::clone(p) }),
        );
        if let Some(a) = &c.alias {
            vfs::devices::make_dev_alias(
                alloc::format!("dsp.{a}").as_bytes(),
                dsp_path(c.unit).as_bytes(),
            );
        }
        vfs::devices::make_dev(
            alloc::format!("midi{}.0", c.unit).as_bytes(),
            0o666,
            0,
            0,
            Arc::new(MidiNode),
        );
        m.log(format_args!(
            "{}: <{}>{}",
            p.nameunit(),
            c.desc,
            c.attach_info
        ));
        device_sysctls(s, p);
    }

    fn removed(&self, s: &Sleepable, p: &Arc<Pcm>) {
        let c = p.config();
        vfs::devices::destroy_dev(s, mixer_path(c.unit).as_bytes());
        if let Some(a) = &c.alias {
            vfs::devices::destroy_dev(s, alloc::format!("dsp.{a}").as_bytes());
        }
        vfs::devices::destroy_dev(s, dsp_path(c.unit).as_bytes());
        bus::manager().notify("SND", "CONN", "NODEV", None);
        vfs::devices::destroy_dev(s, alloc::format!("midi{}.0", c.unit).as_bytes());
        bus::manager().log(format_args!("{}: detached", p.nameunit()));
    }
}

/// `dev.pcm.N`'s own values (the node itself, and its `%` values, the bus made).
fn device_sysctls(s: &Sleepable, p: &Arc<Pcm>) {
    let unit = p.config().unit;
    let p = Arc::clone(p);
    bus::manager().sysctl(s, &mut |t| {
        let Some(n) = bus::device_node(t, "pcm", unit) else { return };
        let _ = t.add_value(n, Number::Auto, "mode",
            "mode (1=mixer, 2=play, 4=rec. The values are OR'ed if more than one mode is supported)",
            Value::int(7));
        let q = Arc::clone(&p);
        let r = Arc::clone(&p);
        let _ = t.add_writable(n, Number::Auto, "bitperfect",
            "bit-perfect playback/recording (0=disable, 1=enable)", 0,
            Value::Int(Box::new(move || i32::from(q.settings.lock().bitperfect))),
            sysctl::int_writer(move |v| {
                r.settings.lock().bitperfect = v != 0;
                Ok(())
            }));
        let _ = t.add_value(n, Number::Auto, "buffersize", "allocated buffer size", Value::int(2048));
        for dir in ["rec", "play"] {
            let Ok(d) = t.add_node(n, Number::Auto, dir,
                if dir == "rec" { "recording channels node" } else { "playback channels node" }) else { continue };
            let _ = t.add_value(d, Number::Auto, "vchanformat", "virtual channel mixing format", Value::text("s16le:2.0"));
            let _ = t.add_value(d, Number::Auto, "vchanrate", "virtual channel mixing speed/rate", Value::int(48000));
            let _ = t.add_value(d, Number::Auto, "vchanmode",
                "vchan format/rate selection: 0=fixed, 1=passthrough, 2=adaptive", Value::text("fixed"));
            let _ = t.add_value(d, Number::Auto, "vchans", "virtual channels enabled", Value::int(1));
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Boot

/// A `hw.snd` integer.
struct Knob {
    name: &'static str,
    descr: &'static str,
    value: AtomicI32,
}

macro_rules! knobs {
    ($($name:literal $v:literal $d:literal),* $(,)?) => {
        static KNOBS: [Knob; [$($name),*].len()] = [$(Knob { name: $name, descr: $d, value: AtomicI32::new($v) }),*];
    };
}

knobs! {
    "verbose" 0 "verbosity level",
    "vchans_enable" 1 "enable virtual channels",
    "default_auto" 1 "assign default unit to a newly attached device",
    "vpc_mixer_bypass" 1 "Mixer bypass virtual channel volume",
    "feeder_rate_quality" 1 "sample rate converter quality (0=ZOH, 1=linear, 2=sinc)",
    "feeder_rate_round" 25 "sample rate converter rounding threshold",
    "feeder_rate_max" 2016000 "maximum allowable sample rate",
    "feeder_rate_min" 1 "minimum allowable sample rate",
    "feeder_rate_polyphase_max" 183040 "maximum allowable polyphase sample rate",
    "feeder_eq_exact_rate" 0 "force exact rate match",
    "feeder_chain_mode" 4 "feeder chain mode",
    "basename_clone" 1 "allow basename clone",
    "compat_linux_mmap" 0 "linux mmap compatibility (0=disable, 1=enable)",
    "syncdelay" -1 "append (0-1) or prepend (-1) delay for SNDCTL_DSP_SYNC",
    "usefrags" 0 "prefer the fragment settings of the program",
    "vpc_reset" 0 "reset volume on all channels",
    "vpc_0db" 45 "volume gain at 0dB",
    "vpc_autoreset" 1 "automatically reset channels volume to 0db",
    "timeout" 5 "maximum time to wait for a transfer to finish",
    "latency_profile" 1 "buffering latency profile (0=aggressive, 1=safe)",
    "latency" 2 "buffering latency (0=low ... 10=high)",
    "report_soft_matrix" 1 "report software matrix to the userland",
    "report_soft_formats" 1 "report software formats to the userland",
}

/// `hw.snd.*`. The order is the one `sysctl hw.snd` listed on FreeBSD 15.1.
pub(crate) fn sysctl_init(s: &Sleepable) {
    registry::set_observer(&FACES);
    crate::sysctl::with(s, |t| {
        let hw = t.child(t.root(), "hw").expect("hw node");
        let snd = t
            .add_node(hw, Number::Auto, "snd", "Sound driver")
            .expect("hw.snd");
        let int = |t: &mut sysctl::Tree, k: &'static Knob| {
            let _ = t.add_writable(
                snd,
                Number::Auto,
                k.name,
                k.descr,
                0,
                Value::Int(Box::new(|| k.value.load(Ordering::Relaxed))),
                sysctl::int_writer(|v| {
                    k.value.store(v, Ordering::Relaxed);
                    Ok(())
                }),
            );
        };
        let by = |n: &str| KNOBS.iter().find(|k| k.name == n).expect("a knob");
        for n in ["verbose", "vchans_enable"] {
            int(t, by(n));
        }
        let _ = t.add_writable(
            snd,
            Number::Auto,
            "default_unit",
            "default sound device",
            0,
            Value::Int(Box::new(registry::default_unit)),
            sysctl::int_writer(registry::set_default_unit),
        );
        for n in [
            "default_auto",
            "vpc_mixer_bypass",
            "feeder_rate_quality",
            "feeder_rate_round",
            "feeder_rate_max",
            "feeder_rate_min",
            "feeder_rate_polyphase_max",
        ] {
            int(t, by(n));
        }
        let _ = t.add_value(
            snd,
            Number::Auto,
            "feeder_rate_presets",
            "compatible rate presets",
            Value::text("100:8:0.85 100:36:0.92 100:164:0.97"),
        );
        int(t, by("feeder_eq_exact_rate"));
        let _ = t.add_value(
            snd,
            Number::Auto,
            "feeder_eq_presets",
            "equalizer presets",
            Value::text(
                "PEQ:16000,0.2500,62,0.2500:-9,9,1.0:44100,48000,88200,96000,176400,192000",
            ),
        );
        for n in [
            "feeder_chain_mode",
            "basename_clone",
            "compat_linux_mmap",
            "syncdelay",
            "usefrags",
            "vpc_reset",
            "vpc_0db",
            "vpc_autoreset",
            "timeout",
            "latency_profile",
            "latency",
            "report_soft_matrix",
            "report_soft_formats",
        ] {
            int(t, by(n));
        }
    });
    // Devices that attached before the face was there (a codec on the PCI bus) get their nodes now.
    for p in registry::all() {
        registry::Observer::added(&FACES, s, &p);
    }
}

/// Makes `/dev/sndstat`, `root:wheel` 0644, and teaches `/dev/dsp` and `/dev/mixer` to be the
/// default device's (the clone handler of `hw.snd.basename_clone`).
pub(crate) fn make_dev() {
    crate::fs::devfs::add(b"sndstat", 0o644, 0, 0, Arc::new(Sndstat));
    crate::fs::devfs::add_cloner(clone);
}

fn clone(_s: &Sleepable, name: &[u8]) -> crate::fs::devfs::CloneResult {
    use crate::fs::devfs::CloneResult;
    let base = match name {
        b"dsp" => "dsp",
        b"mixer" => "mixer",
        _ => return CloneResult::NotMine,
    };
    let unit = registry::default_unit();
    match u32::try_from(unit).ok().and_then(registry::unit) {
        Some(p) => CloneResult::Made(alloc::format!("{base}{}", p.config().unit).into_bytes()),
        None => CloneResult::NotMine,
    }
}
