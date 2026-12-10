// SPDX-License-Identifier: BSD-2-Clause
//! Pipes. As on FreeBSD, both ends of a pipe read and write: each end has
//! a buffer the other end writes into.
//!
//! The buffer the first end reads starts at `PIPE_SIZE` (16 KiB), the
//! other at `SMALL_PIPE_SIZE` (a page); each is allocated on its first
//! write. A write grows its buffer, doubling, until what is there and what
//! comes fit, up to `BIG_PIPE_SIZE` (64 KiB). A write of at most
//! `PIPE_BUF` bytes goes in whole or waits; a larger one goes in pieces as
//! room appears. (FreeBSD also shrinks buffers when pipe memory runs low.) Reading returns what is
//! there, or waits for something; once the writing end is closed it
//! returns 0 (end of file). Writing with the reading end closed fails with
//! `EPIPE`; the caller sends `SIGPIPE`.
//!
//! The buffer's lock is held while user memory is copied (a fault may
//! sleep). What sleepers wait for (bytes there, room free, an end closed)
//! is mirrored in atomics, since a wait condition runs under the wait
//! queue's spin lock.
//!
//! Each direction has a [`Notify`] its readers and writers poll and
//! watch (`pipe_sel`); every read, write, and close notifies it.
//!
//! FreeBSD's direct-write path (mapping a writer's pages for the reader)
//! is not implemented.
//!
//! Behavior reference: sys/kern/sys_pipe.c.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use abi::errno::Errno;
use abi::event::{
    EV_EOF, EVFILT_READ, EVFILT_WRITE, Kevent, POLLHUP, POLLIN, POLLINIGNEOF, POLLOUT, POLLRDNORM,
    POLLWRNORM,
};
use abi::fcntl::{FREAD, FWRITE, PIPE_BUF};
use abi::stat::{S_IFIFO, Stat};
use abi::time::Timespec;
use event::{Filter, Knote, Note, Notify, Wake};
use sched::lock::{LockClass, Mutex};
use sched::{Sleepable, WaitQueue};
use vfs::Uio;

/// `SMALL_PIPE_SIZE`, `PIPE_SIZE`, and `BIG_PIPE_SIZE`.
const SMALL_PIPE_SIZE: usize = 4096;
const PIPE_SIZE: usize = 16 * 1024;
const BIG_PIPE_SIZE: usize = 64 * 1024;
/// A transfer of at least this much wakes the other side before it
/// copies: a sleeper takes microseconds to run again (an interrupt to its
/// CPU, which has halted), and so does the copy, so the one is spent
/// during the other. The sleeper then finds `ring` held and waits for it
/// as for any mutex whose owner is running. Below this the copy is over
/// long before the sleeper is up, and one wakeup after it is enough.
/// Only a sleeper whose CPU has halted is woken early: one whose CPU
/// still spins in its idle loop runs at once, and early would only wait
/// for `ring` (a 64 KiB `pipe.bw` write on the Orange Pi's A720s: 9.45 us
/// woken early always, 8.8 us not).
const EARLY_WAKE: usize = 4096;

static PIPE_LOCK: LockClass = LockClass::new("pipe", 400);

/// Pipes' inode numbers (`pipe_ino`).
static NEXT_INO: AtomicU64 = AtomicU64::new(1);
/// `st_dev` of every pipe (FreeBSD's `pipedev_ino`).
const PIPE_DEV: u64 = 0xffff_fffe;

/// A circular buffer.
struct Ring {
    /// Whose user's pipe buffer total the data is charged to (`pp_owner->cr_ruidinfo`).
    owner: Option<Arc<crate::uidinfo::UserInfo>>,
    /// What is charged to the owner: the size the buffer has, or will have once it is written
    /// (`pipespace_new` makes it at creation; here the memory waits for the first write).
    charged: usize,
    data: Vec<u8>,
    head: usize,
    len: usize,
    mtime: Timespec,
    atime: Timespec,
}

impl Drop for Ring {
    fn drop(&mut self) {
        if let Some(o) = &self.owner {
            o.change_pipebuf(-i64::try_from(self.charged).unwrap_or(0), 0);
        }
    }
}

impl Ring {
    const fn new(owner: Option<Arc<crate::uidinfo::UserInfo>>, charged: usize) -> Self {
        Self {
            owner,
            charged,
            data: Vec::new(),
            head: 0,
            len: 0,
            mtime: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            atime: Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        }
    }

    /// Makes the buffer `size` bytes (at least its contents), keeping
    /// what is in it.
    fn resize(&mut self, size: usize) -> Result<usize, Errno> {
        // `pipespace_new`: the size is charged to the pipe's user, held to `RLIMIT_PIPEBUF`; a
        // first buffer that does not fit falls back to a page.
        let had = i64::try_from(self.charged).unwrap_or(i64::MAX);
        if let Some(o) = &self.owner {
            let diff = i64::try_from(size).unwrap_or(i64::MAX) - had;
            let max = if diff > 0 {
                crate::uidinfo::lim_cur(abi::resource::rlimit::PIPEBUF)
            } else {
                0
            };
            if !o.change_pipebuf(diff, max) {
                return Err(Errno::ENOMEM);
            }
        }
        let mut v = Vec::new();
        if v.try_reserve_exact(size).is_err() {
            if let Some(o) = &self.owner {
                o.change_pipebuf(had - i64::try_from(size).unwrap_or(i64::MAX), 0);
            }
            return Err(Errno::ENOMEM);
        }
        let first = self.len.min(self.data.len() - self.head);
        v.extend_from_slice(&self.data[self.head..self.head + first]);
        v.extend_from_slice(&self.data[..self.len - first]);
        v.resize(size, 0);
        self.data = v;
        self.head = 0;
        self.charged = size;
        Ok(size)
    }

    /// Moves up to `uio.resid()` bytes out.
    fn read(&mut self, uio: &mut dyn Uio) -> Result<usize, Errno> {
        let mut done = 0;
        while self.len > 0 && uio.resid() > 0 {
            let run = self.len.min(self.data.len() - self.head);
            let n = uio.copy_out(&self.data[self.head..self.head + run])?;
            self.head = (self.head + n) % self.data.len();
            self.len -= n;
            done += n;
            if n < run {
                break;
            }
        }
        if self.len == 0 {
            self.head = 0;
        }
        Ok(done)
    }

    /// Moves up to `max` bytes in.
    fn write(&mut self, uio: &mut dyn Uio, max: usize) -> Result<usize, Errno> {
        let cap = self.data.len();
        let mut done = 0;
        while done < max && self.len < cap {
            let tail = (self.head + self.len) % cap;
            let run = (cap - self.len).min(cap - tail).min(max - done);
            let n = uio.copy_in(&mut self.data[tail..tail + run])?;
            self.len += n;
            done += n;
            if n < run {
                break;
            }
        }
        Ok(done)
    }
}

/// One direction: the buffer one end reads and the other writes.
struct Channel {
    ring: Mutex<Ring>,
    /// The buffer's size when first written.
    initial: usize,
    /// Mirrors of `ring.len` and `ring.data.len()` for wait conditions.
    len: AtomicUsize,
    cap: AtomicUsize,
    reader_gone: AtomicBool,
    writer_gone: AtomicBool,
    /// A writer is copying at least `EARLY_WAKE` bytes in, or a reader
    /// out, with `ring` held: it woke the other side first, which then
    /// waits for `ring` rather than sleep again.
    incoming: AtomicBool,
    outgoing: AtomicBool,
    /// A reader found it empty, or a writer full, and is going to sleep
    /// (`PIPE_WANTR`, `PIPE_WANTW`): the other side wakes it, and takes
    /// no wait queue's lock while nobody sleeps. The flag is the other
    /// side's to clear when it wakes everyone; a sleeper that finds on
    /// waking that another took what it woke for sets it again, in its
    /// wait condition (`FreeBSD`'s loop sets it before each `msleep`), as
    /// the waker clears it once and the next write would otherwise find
    /// nobody wanted. Set before the condition looks at `len` and `cap`,
    /// and cleared by an exchange after the other side's store to them,
    /// so one of the two sees the other.
    want_read: AtomicBool,
    want_write: AtomicBool,
    /// Readers waiting for bytes, writers waiting for room.
    readable: WaitQueue,
    writable: WaitQueue,
    /// Its pollers and knotes; a FIFO's pipes share the FIFO's.
    notify: ChannelNotify,
}

/// A channel's `Notify`: its own, in the pipe (FreeBSD's `pipe_sel` lies
/// in `struct pipe`), so a `poll` over many pipes touches no object but
/// the pipes; or a FIFO's, which its vnode shares.
enum ChannelNotify {
    Own(Notify),
    Shared(Arc<Notify>),
}

impl core::ops::Deref for ChannelNotify {
    type Target = Notify;

    fn deref(&self) -> &Notify {
        match self {
            Self::Own(n) => n,
            Self::Shared(n) => n,
        }
    }
}

impl Channel {
    /// A channel whose buffer, of `initial` bytes (a page if the user may not have that many
    /// and `fallback`), is charged to `owner` now (`pipespace_new`).
    fn new(
        initial: usize,
        notify: ChannelNotify,
        owner: Option<Arc<crate::uidinfo::UserInfo>>,
        fallback: bool,
    ) -> Result<Self, Errno> {
        let mut initial = initial;
        if let Some(o) = &owner {
            let max = crate::uidinfo::lim_cur(abi::resource::rlimit::PIPEBUF);
            let want = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
            if !o.change_pipebuf(want(initial), max) {
                if !(fallback && initial > SMALL_PIPE_SIZE)
                    || !o.change_pipebuf(want(SMALL_PIPE_SIZE), max)
                {
                    return Err(Errno::ENOMEM);
                }
                initial = SMALL_PIPE_SIZE;
            }
        }
        Ok(Self {
            ring: Mutex::new(
                &PIPE_LOCK,
                Ring::new(owner.clone(), if owner.is_some() { initial } else { 0 }),
            ),
            initial,
            len: AtomicUsize::new(0),
            cap: AtomicUsize::new(initial),
            reader_gone: AtomicBool::new(false),
            writer_gone: AtomicBool::new(false),
            incoming: AtomicBool::new(false),
            outgoing: AtomicBool::new(false),
            want_read: AtomicBool::new(false),
            want_write: AtomicBool::new(false),
            readable: WaitQueue::new(),
            writable: WaitQueue::new(),
            notify,
        })
    }

    fn room(&self) -> usize {
        // Acquire: pairs with the release stores made under the lock.
        self.cap
            .load(Ordering::Acquire)
            .saturating_sub(self.len.load(Ordering::Acquire))
    }
}

/// A pipe: two ends, `0` and `1`; end `i` reads channel `i` and writes
/// channel `1 - i`.
pub(crate) struct Pipe {
    channels: [Channel; 2],
    ino: [u64; 2],
    ctime: Timespec,
    /// A FIFO's (`PIPE_TYPE_NAMED`): its `Notify` outlives the pipe.
    named: bool,
}

/// One end of a pipe; dropping it closes it.
pub(crate) struct End {
    pipe: Arc<Pipe>,
    side: usize,
}

/// A new pipe's two ends.
pub(crate) fn pair() -> Result<(End, End), Errno> {
    let owner = crate::proc::Process::with_current(|p| p.vm_account());
    pair_with(None, owner)
}

/// A FIFO's pipe, notifying the FIFO's `notify`.
pub(crate) fn named(notify: &Arc<Notify>) -> (End, End) {
    // A FIFO's pipe is no user's: it is charged to no one, so it cannot be refused.
    match pair_with(Some(notify), None) {
        Ok(ends) => ends,
        Err(_) => unreachable!("a pipe charged to no one"),
    }
}

fn pair_with(
    notify: Option<&Arc<Notify>>,
    owner: Option<Arc<crate::uidinfo::UserInfo>>,
) -> Result<(End, End), Errno> {
    let ino = NEXT_INO.fetch_add(2, Ordering::Relaxed);
    let n = || {
        notify.map_or_else(
            || ChannelNotify::Own(Notify::new()),
            |n| ChannelNotify::Shared(Arc::clone(n)),
        )
    };
    let pipe = Arc::new(Pipe {
        channels: [
            Channel::new(PIPE_SIZE, n(), owner.clone(), true)?,
            Channel::new(SMALL_PIPE_SIZE, n(), owner, false)?,
        ],
        ino: [ino, ino + 1],
        ctime: super::now_coarse(),
        named: notify.is_some(),
    });
    Ok((
        End {
            pipe: Arc::clone(&pipe),
            side: 0,
        },
        End { pipe, side: 1 },
    ))
}

impl End {
    fn rx(&self) -> &Channel {
        &self.pipe.channels[self.side]
    }

    fn tx(&self) -> &Channel {
        &self.pipe.channels[1 - self.side]
    }

    /// Which of the pipe's two ends it is.
    pub(crate) fn side(&self) -> usize {
        self.side
    }

    /// Bytes waiting to be read (`FIONREAD`).
    pub(crate) fn readable(&self) -> usize {
        self.rx().len.load(Ordering::Acquire)
    }

    pub(crate) fn read(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        let ch = self.rx();
        if uio.resid() == 0 {
            return Ok(0);
        }
        loop {
            {
                let mut r = ch.ring.lock(s);
                if r.len > 0 {
                    let early = r.len.min(uio.resid()) >= EARLY_WAKE;
                    if early {
                        ch.outgoing.store(true, Ordering::Release);
                        ch.writable.wake_all_if_halted();
                    }
                    let n = r.read(uio);
                    if early {
                        ch.outgoing.store(false, Ordering::Release);
                    }
                    let n = n?;
                    r.atime = super::now_coarse();
                    ch.len.store(r.len, Ordering::Release);
                    drop(r);
                    if ch.want_write.swap(false, Ordering::SeqCst) {
                        ch.writable.wake_all();
                    }
                    ch.notify.notify(0);
                    return Ok(n);
                }
                // Under the lock a writer fills it under: it sees this
                // or we see its bytes.
                if !nonblock {
                    ch.want_read.store(true, Ordering::SeqCst);
                }
            }
            if ch.writer_gone.load(Ordering::Acquire) {
                return Ok(0);
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            let _w = sched::wait_message("piperd");
            crate::signal::sleep(
                s,
                &ch.readable,
                || {
                    ch.want_read.store(true, Ordering::SeqCst);
                    ch.len.load(Ordering::SeqCst) > 0
                        || ch.incoming.load(Ordering::Acquire)
                        || ch.writer_gone.load(Ordering::Acquire)
                },
                None,
            )?;
        }
    }

    /// Writes `uio`; returns what went in, which is everything unless the
    /// end is non-blocking or a signal came after some went in.
    pub(crate) fn write(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        let ch = self.tx();
        let total = uio.resid();
        let mut done = 0;
        loop {
            if ch.reader_gone.load(Ordering::Acquire) {
                return Err(Errno::EPIPE);
            }
            // Small writes are atomic: they wait for room for all of it.
            let need = if total <= PIPE_BUF { uio.resid() } else { 1 };
            {
                let mut r = ch.ring.lock(s);
                // Room for what is there and what comes, if it can be had.
                let mut size = if r.data.is_empty() {
                    ch.initial
                } else {
                    r.data.len()
                };
                size = size.max(SMALL_PIPE_SIZE);
                while size < r.len + uio.resid() && size < BIG_PIPE_SIZE {
                    size *= 2;
                }
                if size != r.data.len() {
                    // A buffer that cannot grow (the user's limit) stays as it is
                    // (`pipe_write` ignores `pipespace`'s failure).
                    match r.resize(size) {
                        Ok(n) => ch.cap.store(n, Ordering::Release),
                        // The first write makes the buffer already charged.
                        Err(e) if r.data.is_empty() => {
                            let charged = r.charged;
                            if charged == 0 {
                                return Err(e);
                            }
                            let n = r.resize(charged)?;
                            ch.cap.store(n, Ordering::Release);
                        }
                        Err(_) => {}
                    }
                }
                if r.data.len() - r.len >= need {
                    let max = uio.resid();
                    let early = max.min(r.data.len() - r.len) >= EARLY_WAKE;
                    if early {
                        ch.incoming.store(true, Ordering::Release);
                        ch.readable.wake_all_if_halted();
                    }
                    let n = r.write(uio, max);
                    if early {
                        ch.incoming.store(false, Ordering::Release);
                    }
                    let n = n?;
                    r.mtime = super::now_coarse();
                    ch.len.store(r.len, Ordering::Release);
                    if uio.resid() != 0 && !nonblock {
                        ch.want_write.store(true, Ordering::SeqCst);
                    }
                    drop(r);
                    done += n;
                    if ch.want_read.swap(false, Ordering::SeqCst) {
                        ch.readable.wake_all();
                    }
                    ch.notify.notify(0);
                } else if !nonblock {
                    ch.want_write.store(true, Ordering::SeqCst);
                }
            }
            if uio.resid() == 0 {
                return Ok(done);
            }
            if nonblock {
                return if done > 0 {
                    Ok(done)
                } else {
                    Err(Errno::EAGAIN)
                };
            }
            let _w = sched::wait_message("pipewr");
            let woke = crate::signal::sleep(
                s,
                &ch.writable,
                || {
                    ch.want_write.store(true, Ordering::SeqCst);
                    ch.room() >= need
                        || ch.outgoing.load(Ordering::Acquire)
                        || ch.reader_gone.load(Ordering::Acquire)
                },
                None,
            );
            if let Err(e) = woke {
                return if done > 0 { Ok(done) } else { Err(e) };
            }
        }
    }

    /// `fstat` of this end: what waits in its buffer, and when the
    /// buffer was last read and written (its creation, before either).
    pub(crate) fn stat(&self, s: &Sleepable) -> Stat {
        let ch = self.rx();
        let (size, atime, mtime) = {
            let r = ch.ring.lock(s);
            (r.len, r.atime, r.mtime)
        };
        let ctime = self.pipe.ctime;
        let or_ctime = |t: Timespec| if t == Timespec::default() { ctime } else { t };
        let page = usize::try_from(vm::PAGE_SIZE).unwrap_or(usize::MAX);
        Stat {
            st_dev: PIPE_DEV,
            st_ino: self.pipe.ino[self.side],
            st_mode: S_IFIFO,
            st_blksize: i32::try_from(page).unwrap_or(i32::MAX),
            st_size: i64::try_from(size).unwrap_or(i64::MAX),
            st_blocks: i64::try_from(size.div_ceil(page)).unwrap_or(i64::MAX),
            st_atim: or_ctime(atime),
            st_mtim: or_ctime(mtime),
            st_ctim: ctime,
            ..Stat::default()
        }
    }
}

impl Pipe {
    /// Bytes waiting in channel `side`.
    pub(crate) fn len(&self, side: usize) -> usize {
        self.channels[side].len.load(Ordering::Acquire)
    }

    /// Room in channel `side`.
    pub(crate) fn room(&self, side: usize) -> usize {
        self.channels[side].room()
    }
}

impl End {
    /// Its pipe, which a FIFO's filters read.
    pub(crate) fn pipe(&self) -> &Arc<Pipe> {
        &self.pipe
    }

    /// `pipe_poll` for a file open with `fflags`: a poller is registered
    /// only when nothing is ready (`revents == 0`), and looks again after.
    pub(crate) fn poll(&self, fflags: u32, events: i16, w: Option<&Arc<dyn Wake>>) -> i16 {
        let revents = self.look(fflags, events);
        let Some(w) = w.filter(|_| revents == 0) else {
            return revents;
        };
        let (rx, tx) = (self.rx(), self.tx());
        // Registered whatever is asked: `POLLHUP` comes unasked.
        if fflags & FREAD != 0 {
            rx.notify.record(w);
        }
        if fflags & FWRITE != 0 && !tx.reader_gone.load(Ordering::Acquire) {
            tx.notify.record(w);
        }
        self.look(fflags, events)
    }

    /// What [`End::poll`] reports now.
    fn look(&self, fflags: u32, events: i16) -> i16 {
        let (rx, tx) = (self.rx(), self.tx());
        let mut revents = 0;
        if fflags & FREAD != 0
            && events & (POLLIN | POLLRDNORM) != 0
            && rx.len.load(Ordering::Acquire) > 0
        {
            revents |= events & (POLLIN | POLLRDNORM);
        }
        let peer_gone = tx.reader_gone.load(Ordering::Acquire);
        if fflags & FWRITE != 0
            && events & (POLLOUT | POLLWRNORM) != 0
            && (peer_gone || tx.room() >= PIPE_BUF)
        {
            revents |= events & (POLLOUT | POLLWRNORM);
        }
        if events & POLLINIGNEOF == 0 && rx.writer_gone.load(Ordering::Acquire) {
            if fflags & FREAD != 0 {
                revents |= events & (POLLIN | POLLRDNORM);
            }
            if peer_gone {
                revents |= POLLHUP;
            }
        }
        revents
    }

    /// `pipe_kqfilter`: a filter the end is not open for never fires.
    pub(crate) fn kqfilter(&self, fflags: u32, kev: &Kevent) -> Result<Box<dyn Filter>, Errno> {
        match kev.filter {
            EVFILT_READ if fflags & FREAD == 0 => Ok(Box::new(crate::event::Never)),
            EVFILT_WRITE if fflags & FWRITE == 0 => Ok(Box::new(crate::event::Never)),
            EVFILT_READ => Ok(Box::new(PipeRead {
                pipe: Arc::clone(&self.pipe),
                side: self.side,
            })),
            EVFILT_WRITE => {
                if self.tx().reader_gone.load(Ordering::Acquire) {
                    return Err(Errno::EPIPE);
                }
                Ok(Box::new(PipeWrite {
                    pipe: Arc::clone(&self.pipe),
                    side: 1 - self.side,
                }))
            }
            _ => Err(Errno::EINVAL),
        }
    }
}

/// `pipe_rfiltops`: `data` the bytes waiting; `EV_EOF` once the writer
/// has gone.
pub(crate) struct PipeRead {
    pub(crate) pipe: Arc<Pipe>,
    /// The channel read.
    pub(crate) side: usize,
}

impl PipeRead {
    fn ch(&self) -> &Channel {
        &self.pipe.channels[self.side]
    }

    /// `filt_piperead`; `eof_counts` is false for a FIFO reader no writer
    /// has come to since it opened.
    pub(crate) fn check(&self, note: &mut Note, eof_counts: bool) -> bool {
        let ch = self.ch();
        note.kev.data = i64::try_from(ch.len.load(Ordering::Acquire)).unwrap_or(i64::MAX);
        if ch.writer_gone.load(Ordering::Acquire) && eof_counts {
            note.kev.flags |= EV_EOF;
            return true;
        }
        note.kev.flags &= !EV_EOF;
        note.kev.data > 0
    }
}

impl Filter for PipeRead {
    fn attach(&self, kn: &Arc<Knote>) -> Result<(), Errno> {
        self.ch().notify.add(kn);
        Ok(())
    }

    fn detach(&self, kn: &Knote) {
        self.ch().notify.remove(kn);
    }

    fn event(&self, _kn: &Knote, note: &mut Note, _hint: u64) -> bool {
        self.check(note, true)
    }

    fn level(&self) -> bool {
        true
    }

    fn fork(&self, _kn: &Knote) -> Option<Box<dyn Filter>> {
        Some(Box::new(Self {
            pipe: Arc::clone(&self.pipe),
            side: self.side,
        }))
    }
}

/// `pipe_wfiltops`: `data` the room left; `EV_EOF` once the reader has
/// gone.
pub(crate) struct PipeWrite {
    pub(crate) pipe: Arc<Pipe>,
    /// The channel written.
    pub(crate) side: usize,
}

impl Filter for PipeWrite {
    fn attach(&self, kn: &Arc<Knote>) -> Result<(), Errno> {
        self.pipe.channels[self.side].notify.add(kn);
        Ok(())
    }

    fn detach(&self, kn: &Knote) {
        self.pipe.channels[self.side].notify.remove(kn);
    }

    /// `filt_pipewrite`.
    fn event(&self, _kn: &Knote, note: &mut Note, _hint: u64) -> bool {
        let ch = &self.pipe.channels[self.side];
        let gone = ch.reader_gone.load(Ordering::Acquire);
        if !gone || self.pipe.named {
            note.kev.data = i64::try_from(ch.room()).unwrap_or(i64::MAX);
        }
        if gone {
            note.kev.flags |= EV_EOF;
            return true;
        }
        note.kev.flags &= !EV_EOF;
        note.kev.data >= i64::try_from(PIPE_BUF).unwrap_or(i64::MAX)
    }

    fn level(&self) -> bool {
        true
    }

    fn fork(&self, _kn: &Knote) -> Option<Box<dyn Filter>> {
        Some(Box::new(Self {
            pipe: Arc::clone(&self.pipe),
            side: self.side,
        }))
    }
}

impl Drop for End {
    fn drop(&mut self) {
        self.shut();
    }
}

impl End {
    /// A FIFO's side opened again after its last holder left
    /// (`fifo_open` clears `PIPE_EOF`): the pipe, and what it holds, go
    /// on.
    pub(crate) fn reopen(&self) {
        self.rx().reader_gone.store(false, Ordering::Release);
        self.tx().writer_gone.store(false, Ordering::Release);
    }

    /// This end is closed (`pipeclose`), or a FIFO's side has no one left
    /// (`fifo_close` sets `PIPE_EOF`), which [`Self::reopen`] undoes.
    pub(crate) fn shut(&self) {
        let (rx, tx) = (self.rx(), self.tx());
        // `pipeclose`: this end's watchers look once more while it is still
        // there (a writer's knote keeps the room it last saw).
        rx.notify.notify(0);
        rx.reader_gone.store(true, Ordering::Release);
        tx.writer_gone.store(true, Ordering::Release);
        // Writers into this end get `EPIPE`; readers of the other, the end.
        rx.writable.wake_all();
        tx.readable.wake_all();
        // Those of this end's are done with it (a FIFO's watchers stay,
        // for the FIFO's next pipe); the other end's see the end.
        if self.pipe.named {
            rx.notify.notify(0);
        } else {
            rx.notify.clear();
        }
        tx.notify.notify(0);
    }
}
