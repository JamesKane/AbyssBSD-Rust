// SPDX-License-Identifier: BSD-2-Clause
//! Netlink sockets as open files (`PF_NETLINK`, `SOCK_RAW` or
//! `SOCK_DGRAM`): a write is a buffer of requests the kernel answers at
//! once ([`inet::netlink::handle`]), its replies queued as one record
//! for the next read, as FreeBSD's `nl_process_nbuf` writes them to the
//! socket's receive buffer.
//!
//! `NETLINK_ROUTE` is served, and its sockets hear the link, address, and
//! route notifications of the groups they join; `NETLINK_GENERIC` has
//! its controller (`nlctrl`) and no other family (no `carp`, `pfsync`,
//! or `wlan` here).
//!
//! Routing sockets (`PF_ROUTE`, `SOCK_RAW`) are the same machinery with
//! one message per record: a write is a routing request
//! ([`net::rtsock::request`]), whose reply goes to every routing socket of
//! the VNET as its announcement, and they hear the VNET's changes.
//!
//! Behavior reference: sys/net/rtsock.c (`rts_attach`, `rts_send`,
//! `rt_dispatch`), sys/netlink/netlink_domain.c (`nl_attach`,
//! `nl_bind`, `nl_assign_port`, `nl_ctloutput`, `nl_soreceive`),
//! sys/netlink/netlink_io.c.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use abi::errno::Errno;
use abi::event::{EVFILT_READ, EVFILT_WRITE, Kevent, POLLIN, POLLOUT, POLLRDNORM, POLLWRNORM};
use abi::netlink::{
    NETLINK_ADD_MEMBERSHIP, NETLINK_CAP_ACK, NETLINK_DROP_MEMBERSHIP, NETLINK_EXT_ACK,
    NETLINK_GENERIC, NETLINK_GET_STRICT_CHK, NETLINK_LIST_MEMBERSHIPS, NETLINK_MSG_INFO,
    NETLINK_ROUTE, SOL_NETLINK,
};
use abi::socket::{
    MSG_DONTWAIT, MSG_NBIO, MSG_PEEK, MSG_TRUNC, SO_DOMAIN, SO_ERROR, SO_PROTOCOL, SO_RCVBUF,
    SO_RCVTIMEO, SO_SNDBUF, SO_SNDTIMEO, SO_TYPE, SOL_SOCKET,
};
use abi::stat::{S_IFSOCK, Stat};
use event::{Filter, Knote, Note, Notify, Wake};
use sched::Sleepable;
use sync::SpinLock;
use vfs::Uio;

use crate::fs::socket::wait_until;

/// `NLSNDQ`, `NLRCVQ`: the buffers' default sizes.
const SPACE: u32 = 65536;

#[derive(Debug)]
struct State {
    queue: VecDeque<Vec<u8>>,
    queued: usize,
    /// The send buffer (`so_snd`'s `nl_queue`): written requests not
    /// processed yet, which wait while the receive buffer is full.
    sendq: VecDeque<Vec<u8>>,
    sendq_bytes: usize,
    rcvbuf: u32,
    sndbuf: u32,
    rcvtimeo: u64,
    ext_ack: bool,
    cap_ack: bool,
    strict: bool,
    msg_info: bool,
    groups: u64,
    port: u32,
    /// A routing socket hears its own replies (`SO_USELOOPBACK`, on by
    /// default: `rts_attach`).
    useloopback: bool,
    /// Shut for reading (`SBS_CANTRCVMORE`) and for writing
    /// (`SBS_CANTSENDMORE`).
    cant_rcv: bool,
    cant_snd: bool,
}

/// A netlink socket (`struct nlpcb`).
pub(crate) struct Nl {
    pub(crate) proto: i32,
    /// A routing socket, and the family it hears (0: all).
    route: Option<u8>,
    /// Its routing table (`so_fibnum`): its creator's, or `SO_SETFIB`'s.
    fib: core::sync::atomic::AtomicU16,
    /// Its creator's VNET (`so_vnet`), which its requests read and change.
    vnet: Arc<net::Vnet>,
    pub(crate) ty: u32,
    /// The process that made it (`nl_process_id`).
    pid: u32,
    state: SpinLock<State>,
    rd: Notify,
    wr: Notify,
}

/// An open netlink socket.
pub(crate) struct NetlinkFile {
    pub(crate) nl: Arc<Nl>,
    uid: u32,
    gid: u32,
}

/// The ports taken (`nl_port`). A socket has none (0) until it is bound
/// or connected: then a process's first takes its pid, others a number
/// of their own (`nl_find_port`, `nl_autobind_port`).
static PORTS: SpinLock<Vec<u32>> = SpinLock::new(Vec::new());
static NEXT_PORT: AtomicU32 = AtomicU32::new(0x8000_0000);

/// Takes `want` as a port, or with 0 one of the caller's (`pid` if free):
/// `EADDRINUSE` if another socket has the one asked for.
fn assign_port(want: u32, pid: u32) -> Result<u32, Errno> {
    let mut p = PORTS.lock();
    let port = if want != 0 {
        if p.contains(&want) {
            return Err(Errno::EADDRINUSE);
        }
        want
    } else if pid != 0 && !p.contains(&pid) {
        pid
    } else {
        // Relaxed: a counter.
        NEXT_PORT.fetch_add(1, Ordering::Relaxed)
    };
    p.push(port);
    Ok(port)
}

impl NetlinkFile {
    /// `nl_attach`: a socket of protocol `proto`.
    ///
    /// # Errors
    ///
    /// `EPROTONOSUPPORT` for a protocol not served.
    pub(crate) fn new(proto: i32, ty: u32, pid: u32, uid: u32, gid: u32) -> Result<Self, Errno> {
        if proto != NETLINK_ROUTE && proto != NETLINK_GENERIC {
            return Err(Errno::EPROTONOSUPPORT);
        }
        Ok(Self::make(proto, None, ty, pid, uid, gid))
    }

    /// `rts_attach`: a routing socket hearing family `af` (0: all).
    pub(crate) fn new_route(af: u8, ty: u32, uid: u32, gid: u32) -> Self {
        Self::make(i32::from(af), Some(af), ty, 0, uid, gid)
    }

    fn make(proto: i32, route: Option<u8>, ty: u32, pid: u32, uid: u32, gid: u32) -> Self {
        let f = Self {
            nl: Arc::new(Nl {
                route,
                fib: core::sync::atomic::AtomicU16::new(
                    crate::proc::Process::current().map_or(0, |p| p.fib.load(Ordering::Relaxed)),
                ),
                proto,
                vnet: super::curvnet(),
                ty,
                pid,
                state: SpinLock::new(State {
                    queue: VecDeque::new(),
                    queued: 0,
                    sendq: VecDeque::new(),
                    sendq_bytes: 0,
                    rcvbuf: SPACE,
                    sndbuf: SPACE,
                    rcvtimeo: 0,
                    ext_ack: false,
                    cap_ack: false,
                    strict: false,
                    msg_info: false,
                    groups: 0,
                    port: 0,
                    useloopback: true,
                    cant_rcv: false,
                    cant_snd: false,
                }),
                rd: Notify::new(),
                wr: Notify::new(),
            }),
            uid,
            gid,
        };
        // It hears its VNET's changes while it is open.
        let l: Arc<dyn net::announce::Listener> = Arc::clone(&f.nl) as _;
        f.nl.vnet.net.listen(&l);
        f
    }

    pub(crate) fn stat(&self) -> Stat {
        Stat {
            st_mode: S_IFSOCK | 0o666,
            st_uid: self.uid,
            st_gid: self.gid,
            st_blksize: i32::try_from(self.nl.state.lock().sndbuf).unwrap_or(i32::MAX),
            st_dev: u64::MAX,
            ..Stat::default()
        }
    }

    /// `write(2)`: a buffer of requests (`nl_sosend`). A routing
    /// socket's is answered at once; a netlink socket's joins the send
    /// buffer, waiting for room there unless `nonblock`, and what the
    /// receive buffer has room to answer is processed.
    pub(crate) fn write(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        let len = uio.resid();
        {
            let st = self.nl.state.lock();
            if st.cant_snd {
                return Err(Errno::EPIPE);
            }
            if len > st.sndbuf as usize {
                return Err(Errno::EMSGSIZE);
            }
        }
        if self.nl.route.is_none() && len < 16 {
            return Err(Errno::ENOBUFS);
        }
        let mut buf = alloc::vec![0u8; len];
        let n = uio.copy_in(&mut buf)?;
        buf.truncate(n);
        if self.nl.route.is_some() {
            self.nl.route_request(&buf)?;
            return Ok(n);
        }
        let mut buf = Some(buf);
        let mut put = || {
            // A reader made room since: the requests that waited go
            // first (see `receive`).
            self.nl.run();
            let mut st = self.nl.state.lock();
            if (st.sndbuf as usize).saturating_sub(st.sendq_bytes) < n {
                return Err(Errno::EAGAIN);
            }
            st.sendq_bytes += n;
            st.sendq.extend(buf.take());
            Ok(())
        };
        if nonblock {
            put()?;
        } else {
            let _w = sched::wait_message("nlsend");
            wait_until(s, &self.nl.wr, 0, put)?;
        }
        self.nl.run();
        Ok(n)
    }

    /// `read(2)`: the next record of replies.
    pub(crate) fn read(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        self.nl.receive(s, uio, 0, nonblock).map(|(n, _)| n)
    }

    pub(crate) fn poll(&self, events: i16, w: Option<&Arc<dyn Wake>>) -> i16 {
        if let Some(w) = w
            && events & (POLLIN | POLLRDNORM) != 0
        {
            self.nl.rd.record(w);
        }
        if let Some(w) = w
            && events & (POLLOUT | POLLWRNORM) != 0
        {
            self.nl.wr.record(w);
        }
        if self.nl.route.is_none() {
            self.nl.run();
        }
        let st = self.nl.state.lock();
        let mut r = 0;
        if st.sendq_bytes < st.sndbuf as usize {
            r |= events & (POLLOUT | POLLWRNORM);
        }
        if !st.queue.is_empty() {
            r |= events & (POLLIN | POLLRDNORM);
        }
        r
    }

    pub(crate) fn kqfilter(&self, kev: &Kevent) -> Result<Box<dyn Filter>, Errno> {
        let read = match kev.filter {
            EVFILT_READ => true,
            EVFILT_WRITE => false,
            _ => return Err(Errno::EINVAL),
        };
        Ok(Box::new(NlFilter {
            nl: Arc::clone(&self.nl),
            read,
        }))
    }

    pub(crate) fn ioctl(&self, req: u32, arg: &mut [u8]) -> Result<usize, Errno> {
        match req {
            abi::ioctl::FIONBIO | abi::ioctl::FIOASYNC => Ok(0),
            // `soo_ioctl`: all that waits to be read (`sbavail`), all
            // that waits to be processed, and the room left for more.
            abi::ioctl::FIONREAD | abi::ioctl::FIONWRITE | abi::ioctl::FIONSPACE => {
                let st = self.nl.state.lock();
                let n = match req {
                    abi::ioctl::FIONREAD => st.queued,
                    abi::ioctl::FIONWRITE => st.sendq_bytes,
                    _ => (st.sndbuf as usize).saturating_sub(st.sendq_bytes),
                };
                drop(st);
                arg.copy_from_slice(&i32::try_from(n).unwrap_or(i32::MAX).to_ne_bytes());
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
        }
    }
}

impl Drop for NetlinkFile {
    fn drop(&mut self) {
        let port = self.nl.state.lock().port;
        if port != 0 {
            PORTS.lock().retain(|&p| p != port);
        }
        self.nl.rd.clear();
        self.nl.wr.clear();
    }
}

impl Nl {
    /// `nl_process_received`: the send buffer's requests are processed,
    /// first written first, for as long as the receive buffer has room
    /// for an answer (`sb_hiwat <= sb_ccc` is a socket stuck until its
    /// reader takes something). Called when a request is written, and
    /// before a read or a poll.
    fn run(&self) {
        loop {
            let buf = {
                let mut st = self.state.lock();
                if st.queued >= st.rcvbuf as usize {
                    return;
                }
                let Some(buf) = st.sendq.pop_front() else {
                    return;
                };
                buf
            };
            self.process(&buf);
            self.state.lock().sendq_bytes -= buf.len();
            self.wr.notify(0);
        }
    }

    /// Processes requests, queueing the replies.
    fn process(&self, buf: &[u8]) {
        use crate::cred::Priv;
        let ctx = {
            let st = self.state.lock();
            inet::netlink::Ctx {
                port: st.port,
                ext_ack: st.ext_ack,
                cap_ack: st.cap_ack,
                may_addaddr: crate::fs::priv_check(Priv::NetAddifaddr).is_ok(),
                may_deladdr: crate::fs::priv_check(Priv::NetDelifaddr).is_ok(),
                may_route: crate::fs::priv_check(Priv::NetRoute).is_ok(),
                may_ifcreate: crate::fs::priv_check(Priv::NetIfcreate).is_ok(),
                may_ifdestroy: crate::fs::priv_check(Priv::NetIfdestroy).is_ok(),
                may_ifdescr: crate::fs::priv_check(Priv::NetSetifdescr).is_ok(),
                may_ifflags: crate::fs::priv_check(Priv::NetSetifflags).is_ok(),
                may_ifmtu: crate::fs::priv_check(Priv::NetSetifmtu).is_ok(),
                fib: self.fib.load(Ordering::Relaxed),
                only4: jail_view(Af::Inet),
                only6: jail_view(Af::Inet6),
            }
        };
        let replies = if self.proto == NETLINK_ROUTE {
            inet::netlink::handle(
                &ctx,
                &inet::netlink::Links {
                    vnet: &self.vnet,
                    clone: &super::clone_ctx(),
                },
                buf,
                crate::time::now_ns() / 1_000_000_000,
            )
        } else {
            inet::netlink::handle_generic(&ctx, buf)
        };
        if replies.is_empty() {
            return;
        }
        {
            // `nl_send`: there was room when the request was taken up,
            // so its answer goes in whole.
            let mut st = self.state.lock();
            st.queued += replies.len();
            st.queue.push_back(replies);
        }
        self.rd.notify(0);
    }

    /// `rts_send`: one routing request, its reply sent to every routing
    /// socket of the VNET (this one's only with `SO_USELOOPBACK`).
    fn route_request(&self, buf: &[u8]) -> Result<(), Errno> {
        let may = crate::fs::priv_check(crate::cred::Priv::NetRoute).is_ok();
        let pid = crate::proc::Process::current().map_or(0, |p| p.pid());
        let mut n = self.vnet.net.lock();
        let fib = self.fib.load(Ordering::Relaxed);
        let (reply, r) = net::rtsock::request(&mut n, buf, pid, may, fib);
        if !reply.is_empty() {
            let family = buf
                .get(core::mem::size_of::<abi::net::RtMsghdr>() + 1)
                .and_then(|af| net::Family::from_af(*af));
            n.outbox.push(net::announce::Event::Reply {
                family,
                msg: reply,
                from: core::ptr::from_ref(self).addr(),
                fib,
            });
        }
        drop(n);
        r
    }

    /// Queues a record for the reader, unless it is full or shut.
    fn queue(&self, rec: Vec<u8>) {
        {
            let mut st = self.state.lock();
            if st.cant_rcv || st.queued + rec.len() > st.rcvbuf as usize {
                return;
            }
            st.queued += rec.len();
            st.queue.push_back(rec);
        }
        self.rd.notify(0);
    }

    /// One look (`nl_soreceive`'s pass over the queue): the whole
    /// messages that fit in `max` bytes, across the queued replies, which
    /// have no boundaries for the reader. If not even the first fits, it
    /// is cut short (`MSG_TRUNC`) and, unless `peek`, lost. The third is
    /// how much the message that did not fit ran over `max`, which a
    /// caller asking with `MSG_TRUNC` adds to its count. A routing
    /// socket's record is one message.
    fn take(&self, max: usize, peek: bool) -> Result<(Vec<u8>, i32, usize), Errno> {
        let mut st = self.state.lock();
        if st.cant_rcv && st.queue.is_empty() {
            return Ok((Vec::new(), 0, 0));
        }
        if self.route.is_some() {
            let rec = if peek {
                st.queue.front().cloned()
            } else {
                st.queue.pop_front()
            };
            let mut rec = rec.ok_or(Errno::EAGAIN)?;
            if !peek {
                st.queued -= rec.len();
            }
            let flags = if rec.len() > max { MSG_TRUNC } else { 0 };
            rec.truncate(max);
            return Ok((rec, flags, 0));
        }
        if st.queue.is_empty() {
            return Err(Errno::EAGAIN);
        }
        let mut out = Vec::new();
        let (mut flags, mut overflow) = (0, 0);
        // Where the reading stops: so many whole replies, and so far
        // into the next.
        let (mut rec, mut at) = (0, 0);
        'scan: while let Some(buf) = st.queue.get(rec) {
            at = 0;
            while at + 16 <= buf.len() {
                let len = u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap_or([0; 4])) as usize;
                let left = buf.len() - at;
                let step = if len < 16 {
                    left
                } else {
                    ((len + 3) & !3).min(left)
                };
                if out.len() + step > max {
                    overflow = out.len() + step - max;
                    if out.is_empty() && max > 0 {
                        flags |= MSG_TRUNC;
                        out.extend_from_slice(&buf[at..at + max]);
                        if !peek {
                            at += step;
                        }
                    }
                    break 'scan;
                }
                out.extend_from_slice(&buf[at..at + step]);
                at += step;
            }
            rec += 1;
            at = 0;
        }
        if !peek {
            let mut gone = 0;
            for _ in 0..rec {
                gone += st.queue.pop_front().map_or(0, |v| v.len());
            }
            if at > 0 {
                if st.queue.front().is_some_and(|f| at >= f.len()) {
                    gone += st.queue.pop_front().map_or(0, |v| v.len());
                } else if let Some(f) = st.queue.front_mut() {
                    f.drain(..at);
                    gone += at;
                }
            }
            st.queued -= gone;
        }
        Ok((out, flags, overflow))
    }

    /// `nl_soreceive`.
    pub(crate) fn receive(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        flags: i32,
        nonblock: bool,
    ) -> Result<(usize, i32), Errno> {
        let nonblock = nonblock || flags & (MSG_DONTWAIT | MSG_NBIO) != 0;
        let peek = flags & MSG_PEEK != 0;
        let max = uio.resid();
        let timeo = self.state.lock().rcvtimeo;
        // `nl_on_transmit` after a read schedules FreeBSD's task, which
        // processes the requests that waited for room some time later:
        // here that is the socket's next read, write or poll, so that
        // what `FIONREAD` says straight after a read is what the read
        // left (netlink_socket's `sizes` test counts on it).
        if self.route.is_none() {
            self.run();
        }
        let (data, f, overflow) = if nonblock {
            self.take(max, peek)?
        } else {
            let _w = sched::wait_message("nlrecv");
            wait_until(s, &self.rd, timeo, || self.take(max, peek))?
        };
        let mut n = uio.copy_out(&data)?;
        // Asked with `MSG_TRUNC`: the length it would have taken.
        if flags & MSG_TRUNC != 0 {
            n += overflow;
        }
        // With room again, a writer that waited for its requests to be
        // taken goes on.
        // A read that emptied the buffer processes them now: a waiter on
        // a kqueue would otherwise see nothing to read for ever.
        if !peek && self.route.is_none() {
            if self.state.lock().queue.is_empty() {
                self.run();
            }
            self.wr.notify(0);
        }
        Ok((n, f))
    }

    /// `nl_createcontrol`: with `NETLINK_MSG_INFO` on, the control message
    /// each read carries: the socket's process and its port, as two
    /// attributes.
    pub(crate) fn control(&self) -> Option<Vec<u8>> {
        use abi::socket::{CMSG_HDR, cmsg_align};
        let st = self.state.lock();
        if !st.msg_info || self.route.is_some() {
            return None;
        }
        let len = CMSG_HDR + 16;
        let mut m = alloc::vec![0u8; cmsg_align(len)];
        m[0..4].copy_from_slice(&u32::try_from(len).unwrap_or(0).to_ne_bytes());
        m[4..8].copy_from_slice(&SOL_NETLINK.to_ne_bytes());
        m[8..12].copy_from_slice(&NETLINK_MSG_INFO.to_ne_bytes());
        // `NLMSGINFO_ATTR_PROCESS_ID`, `NLMSGINFO_ATTR_PORT_ID`.
        for (i, (ty, v)) in [(1u16, self.pid), (2, st.port)].into_iter().enumerate() {
            let at = CMSG_HDR + i * 8;
            m[at..at + 2].copy_from_slice(&8u16.to_ne_bytes());
            m[at + 2..at + 4].copy_from_slice(&ty.to_ne_bytes());
            m[at + 4..at + 8].copy_from_slice(&v.to_ne_bytes());
        }
        Some(m)
    }

    /// `shutdown(2)` on a routing socket (`rts_shutdown`): reading ends
    /// and what is queued goes, writing ends, or both. A netlink socket
    /// has none.
    pub(crate) fn shutdown(&self, how: i32) -> Result<(), Errno> {
        if self.route.is_none() {
            return Err(Errno::EOPNOTSUPP);
        }
        if !(abi::socket::SHUT_RD..=abi::socket::SHUT_RDWR).contains(&how) {
            return Err(Errno::EINVAL);
        }
        {
            let mut st = self.state.lock();
            if how != abi::socket::SHUT_WR {
                st.cant_rcv = true;
                st.queue.clear();
                st.queued = 0;
            }
            if how != abi::socket::SHUT_RD {
                st.cant_snd = true;
            }
        }
        self.rd.notify(0);
        self.wr.notify(0);
        Ok(())
    }

    /// Its name (`sockaddr_nl`).
    pub(crate) fn name(&self, peer: bool) -> Vec<u8> {
        let st = self.state.lock();
        let (pid, groups) = if peer { (0, 0) } else { (st.port, st.groups) };
        let mut sa = alloc::vec![0u8; 12];
        sa[0] = 12;
        sa[1] = abi::inet::AF_NETLINK;
        sa[4..8].copy_from_slice(&pid.to_ne_bytes());
        sa[8..12].copy_from_slice(
            &u32::try_from(groups & 0xffff_ffff)
                .unwrap_or(0)
                .to_ne_bytes(),
        );
        sa
    }

    /// `nl_bind` (`nl_bind_locked`): the port asked for, or with 0 one
    /// of the caller's, `pid` if it is free; a bound socket keeps its
    /// port (`EINVAL` for another). Then its first 32 groups become
    /// those of the address.
    pub(crate) fn bind(&self, sa: &[u8], pid: u32) -> Result<(), Errno> {
        if sa.len() < 12 || sa[1] != abi::inet::AF_NETLINK {
            return Err(Errno::EINVAL);
        }
        let want = u32::from_ne_bytes(sa[4..8].try_into().unwrap_or([0; 4]));
        let groups = u32::from_ne_bytes(sa[8..12].try_into().unwrap_or([0; 4]));
        let mut st = self.state.lock();
        if st.port != 0 {
            if st.port != want {
                return Err(Errno::EINVAL);
            }
        } else {
            st.port = assign_port(want, pid)?;
        }
        st.groups = st.groups & !0xffff_ffff | u64::from(groups);
        Ok(())
    }

    /// `nl_connect`'s `nl_autobind_port`: a socket not bound yet gets a
    /// port.
    pub(crate) fn autobind(&self, pid: u32) -> Result<(), Errno> {
        let mut st = self.state.lock();
        if st.port == 0 {
            st.port = assign_port(0, pid)?;
        }
        Ok(())
    }

    /// `nl_ctloutput`'s set.
    pub(crate) fn setopt(&self, level: i32, name: i32, val: &[u8]) -> Result<(), Errno> {
        let int = || -> Result<i32, Errno> {
            val.get(..4)
                .and_then(|b| b.try_into().ok())
                .map(i32::from_ne_bytes)
                .ok_or(Errno::EINVAL)
        };
        let mut st = self.state.lock();
        match (level, name) {
            (SOL_NETLINK, NETLINK_EXT_ACK) => st.ext_ack = int()? != 0,
            (SOL_NETLINK, NETLINK_CAP_ACK) => st.cap_ack = int()? != 0,
            (SOL_NETLINK, NETLINK_GET_STRICT_CHK) => st.strict = int()? != 0,
            (SOL_NETLINK, NETLINK_MSG_INFO) => st.msg_info = int()? != 0,
            (SOL_NETLINK, NETLINK_ADD_MEMBERSHIP | NETLINK_DROP_MEMBERSHIP) => {
                let g = int()?;
                if !(1..=64).contains(&g) {
                    return Err(Errno::EINVAL);
                }
                let bit = 1u64 << (g - 1);
                if name == NETLINK_ADD_MEMBERSHIP {
                    st.groups |= bit;
                } else {
                    st.groups &= !bit;
                }
            }
            (SOL_SOCKET, SO_RCVBUF | SO_SNDBUF) => {
                let v = int()?;
                if v < 1 {
                    return Err(Errno::EINVAL);
                }
                if name == SO_RCVBUF {
                    st.rcvbuf = v.cast_unsigned();
                } else {
                    st.sndbuf = v.cast_unsigned();
                }
            }
            (SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO) => {
                if val.len() < 16 {
                    return Err(Errno::EINVAL);
                }
                let sec = i64::from_ne_bytes(val[..8].try_into().unwrap_or([0; 8]));
                let usec = i64::from_ne_bytes(val[8..16].try_into().unwrap_or([0; 8]));
                if sec < 0 || !(0..1_000_000).contains(&usec) {
                    return Err(Errno::EDOM);
                }
                if name == SO_RCVTIMEO {
                    st.rcvtimeo = sec.cast_unsigned() * 1_000_000_000 + usec.cast_unsigned() * 1000;
                }
            }
            (SOL_SOCKET, abi::socket::SO_USELOOPBACK) => st.useloopback = int()? != 0,
            (SOL_SOCKET, abi::socket::SO_FIB) => {
                let f = u32::try_from(int()?).map_err(|_| Errno::EINVAL)?;
                if f >= net::numfibs() {
                    return Err(Errno::EINVAL);
                }
                #[allow(clippy::cast_possible_truncation, reason = "below RT_MAXFIBS")]
                self.fib.store(f as u16, Ordering::Relaxed);
            }
            (SOL_SOCKET, _) => {}
            (SOL_NETLINK, _) => return Err(Errno::ENOPROTOOPT),
            _ => return Err(Errno::ENOPROTOOPT),
        }
        Ok(())
    }

    /// `nl_ctloutput`'s get.
    pub(crate) fn getopt(&self, level: i32, name: i32) -> Result<Vec<u8>, Errno> {
        let st = self.state.lock();
        let i = |v: i32| v.to_ne_bytes().to_vec();
        let b = |v: bool| i32::from(v).to_ne_bytes().to_vec();
        Ok(match (level, name) {
            (SOL_NETLINK, NETLINK_EXT_ACK) => b(st.ext_ack),
            (SOL_NETLINK, NETLINK_CAP_ACK) => b(st.cap_ack),
            (SOL_NETLINK, NETLINK_GET_STRICT_CHK) => b(st.strict),
            (SOL_NETLINK, NETLINK_MSG_INFO) => b(st.msg_info),
            (SOL_NETLINK, NETLINK_LIST_MEMBERSHIPS) => st.groups.to_ne_bytes()[..4].to_vec(),
            (SOL_SOCKET, SO_RCVBUF) => i(st.rcvbuf.cast_signed()),
            (SOL_SOCKET, SO_SNDBUF) => i(st.sndbuf.cast_signed()),
            (SOL_SOCKET, SO_TYPE) => i(self.ty.cast_signed()),
            (SOL_SOCKET, SO_PROTOCOL) => i(self.proto),
            (SOL_SOCKET, SO_DOMAIN) if self.route.is_some() => i(i32::from(abi::inet::AF_ROUTE)),
            (SOL_SOCKET, SO_DOMAIN) => i(i32::from(abi::inet::AF_NETLINK)),
            (SOL_SOCKET, abi::socket::SO_USELOOPBACK) => b(st.useloopback),
            (SOL_SOCKET, abi::socket::SO_FIB) => i(i32::from(self.fib.load(Ordering::Relaxed))),
            (SOL_SOCKET, SO_ERROR) => i(0),
            _ => return Err(Errno::ENOPROTOOPT),
        })
    }
}

struct NlFilter {
    nl: Arc<Nl>,
    read: bool,
}

impl Filter for NlFilter {
    fn attach(&self, kn: &Arc<Knote>) -> Result<(), Errno> {
        if self.read {
            self.nl.rd.add(kn);
        } else {
            self.nl.wr.add(kn);
        }
        Ok(())
    }

    fn detach(&self, kn: &Knote) {
        if self.read {
            self.nl.rd.remove(kn);
        } else {
            self.nl.wr.remove(kn);
        }
    }

    fn event(&self, _kn: &Knote, note: &mut Note, _hint: u64) -> bool {
        let st = self.nl.state.lock();
        if self.read {
            note.kev.data = i64::try_from(st.queued).unwrap_or(i64::MAX);
            !st.queue.is_empty()
        } else {
            note.kev.data = i64::from(st.sndbuf);
            true
        }
    }

    fn fork(&self, _kn: &Knote) -> Option<Box<dyn Filter>> {
        Some(Box::new(Self {
            nl: Arc::clone(&self.nl),
            read: self.read,
        }))
    }
}

impl net::announce::Listener for Nl {
    fn event(&self, e: &net::announce::Event) {
        let Some(af) = self.route else {
            // A netlink socket hears the groups it joined.
            let groups = self.state.lock().groups;
            if self.proto == NETLINK_ROUTE
                && groups != 0
                && let Some((g, msg)) =
                    inet::netlink::notify(e, crate::time::now_ns() / 1_000_000_000)
                && groups & (1u64 << (g - 1)) != 0
            {
                self.queue(msg);
            }
            return;
        };
        if let net::announce::Event::Reply { from, .. } = e
            && *from == core::ptr::from_ref(self).addr()
            && !self.state.lock().useloopback
        {
            return;
        }
        // Route messages reach the sockets of their table only.
        let fib = self.fib.load(Ordering::Relaxed);
        match e {
            net::announce::Event::Route { route, .. } if route.fib != fib => return,
            net::announce::Event::Reply { fib: f, .. } if *f != fib => return,
            _ => {}
        }
        let Some((family, msg)) = net::rtsock::announce(e) else {
            return;
        };
        if af != 0 && family.is_some_and(|f| f.af() != af) {
            return;
        }
        self.queue(msg);
    }
}

use inet::jailnet::Af;

/// The addresses of one family the calling process's jail may see (`None`: all of them).
fn jail_view(af: Af) -> Option<alloc::sync::Arc<[net::addr::In6]>> {
    let j = crate::fs::inet::cred().jail?;
    j.restricted(af).then(|| j.addrs(af).into())
}
