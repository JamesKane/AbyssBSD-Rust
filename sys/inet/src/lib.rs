// SPDX-License-Identifier: BSD-2-Clause
//! Internet sockets over loopback (docs/MULTIUSER.md §8.4): `AF_INET` and
//! `AF_INET6` UDP and TCP sockets, their protocol control blocks and the
//! bind and connect rules FreeBSD's `in_pcb.c` and `in6_pcb.c` apply, the
//! loopback interface `lo0` with its addresses and routes, and the
//! records `netstat` and `sockstat` read (`net.inet.*.pcblist`).
//!
//! No packet is built: a datagram goes straight to the socket its
//! destination's lookup finds, and a TCP connection is two sockets whose
//! sends land in each other's receive buffers, flow-controlled by their
//! room, with what does not fit waiting in the sender's send buffer, as
//! FreeBSD's do between acknowledgements. What a program can see of the
//! protocol (connection states, `ECONNREFUSED` from a closed port, an
//! ICMP port unreachable on a connected UDP socket, half-close, resets,
//! `TIME_WAIT` holding a port, the listen queue's limit, urgent data) is
//! FreeBSD's. There is no wire format, retransmission, or congestion
//! control; those are P7's, with the interfaces that need them.
//!
//! As the UNIX-domain crate does, this one holds state only: the kernel
//! copies user memory and sleeps. An operation that would block returns
//! `EWOULDBLOCK`; the kernel waits on [`Socket::rd`] or [`Socket::wr`]
//! and tries again.
//!
//! Locks: the PCB tables ([`pcb::UDB`], [`pcb::TCB`]) hold every
//! address and port, under one spin lock each (FreeBSD's hash lock);
//! each socket's state is its own spin lock, two taken in address order.
//! A table's lock is never taken with a socket's held, and nothing
//! sleeps or touches user memory under any of them.
//!
//! Behavior reference: sys/netinet/in_pcb.c, sys/netinet6/in6_pcb.c,
//! sys/netinet/udp_usrreq.c, sys/netinet6/udp6_usrreq.c,
//! sys/netinet/tcp_usrreq.c, sys/netinet/tcp_input.c (the states a
//! segment moves a connection through), sys/netinet/tcp_subr.c,
//! sys/netinet/ip_output.c (`ip_ctloutput`), sys/netinet6/ip6_output.c
//! (`ip6_ctloutput`), sys/kern/uipc_socket.c, sys/kern/uipc_sockbuf.c.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod cksum;
pub mod export;
pub mod frag6;
pub mod icmp;
pub mod icmp6;
pub mod igmp;
pub mod in6;
pub mod ip;
pub mod ip6;
pub mod jailnet;
mod md5;
pub mod mld6;
pub mod nd6;
pub mod nd6_rtr;
mod opt;
pub mod pcb;
mod pcbhash;
mod poll;
pub mod raw;
pub mod raw6;
pub mod reass;
pub mod splice;
pub mod state;
mod tcp;
#[cfg(test)]
mod tests;
pub mod tls;
mod udp;
mod wheel;
#[cfg(test)]
mod wire6_tests;
#[cfg(test)]
mod wire_tests;

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use abi::errno::Errno;
use abi::inet::{IPPROTO_TCP, IPPROTO_UDP, ss};
use event::Notify;
use sync::PreemptLock;

pub use net::{Family, Vnet, addr, ifnet, netlink, rtmsg};

pub use addr::Sockaddr;
pub use poll::filter;
pub use tcp::{Tstate, Vtcp, hostcache_list};
pub use udp::{Meta, Received, SendCtl, want};

/// A socket's protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proto {
    Udp,
    Tcp,
    /// A raw socket, of the IP protocol its creator named (0 for all).
    Raw(u8),
}

impl Proto {
    /// Its `IPPROTO_*`.
    #[must_use]
    pub const fn number(self) -> i32 {
        match self {
            Self::Udp => IPPROTO_UDP,
            Self::Tcp => IPPROTO_TCP,
            Self::Raw(p) => p as i32,
        }
    }

    /// Its `SOCK_*`.
    #[must_use]
    pub const fn sock_type(self) -> u32 {
        match self {
            Self::Udp => abi::socket::SOCK_DGRAM,
            Self::Tcp => abi::socket::SOCK_STREAM,
            Self::Raw(_) => abi::inet::SOCK_RAW,
        }
    }

    /// Whether it moves datagrams (UDP and raw).
    #[must_use]
    pub const fn is_dgram(self) -> bool {
        !matches!(self, Self::Tcp)
    }
}

/// What the caller may do that needs privilege, decided by the kernel's
/// `priv_check` once per call.
#[derive(Clone, Debug, Default)]
pub struct Cred {
    pub uid: u32,
    /// `PRIV_NETINET_RESERVEDPORT`.
    pub reservedport: bool,
    /// `PRIV_NETINET_REUSEPORT`.
    pub reuseport: bool,
    /// `PRIV_NETINET_BINDANY`.
    pub bindany: bool,
    /// `PRIV_NETINET_RAW`.
    pub raw: bool,
    /// The caller's jail's address policy (`cr_prison`), if it is in a jail.
    pub jail: Option<Arc<jailnet::JailNet>>,
    /// What the caller's user's socket buffers add up to (`so_cred->cr_uidinfo`'s `ui_sbsize`).
    pub sbmeter: Option<Arc<dyn sync::meter::Meter>>,
}

impl Cred {
    /// The superuser's.
    #[must_use]
    pub const fn root() -> Self {
        Self {
            uid: 0,
            reservedport: true,
            reuseport: true,
            bindany: true,
            raw: true,
            jail: None,
            sbmeter: None,
        }
    }
}

/// The tunables (`net.inet.*`), as sysctls read and set them.
pub mod tune {
    use core::sync::atomic::{AtomicI32, AtomicU64};

    /// `net.inet.ip.portrange.*`.
    pub static LOWFIRST: AtomicI32 = AtomicI32::new(1023);
    pub static LOWLAST: AtomicI32 = AtomicI32::new(600);
    pub static FIRST: AtomicI32 = AtomicI32::new(10000);
    pub static LAST: AtomicI32 = AtomicI32::new(65535);
    pub static HIFIRST: AtomicI32 = AtomicI32::new(49152);
    pub static HILAST: AtomicI32 = AtomicI32::new(65535);
    pub static RESERVEDHIGH: AtomicI32 = AtomicI32::new(1023);
    pub static RESERVEDLOW: AtomicI32 = AtomicI32::new(0);
    pub static RANDOMIZED: AtomicI32 = AtomicI32::new(1);
    /// `net.inet.ip.ttl`, `net.inet6.ip6.hlim`.
    pub static IP_TTL: AtomicI32 = AtomicI32::new(64);
    pub static IP6_HLIM: AtomicI32 = AtomicI32::new(64);
    /// `net.inet6.ip6.v6only`.
    pub static V6ONLY: AtomicI32 = AtomicI32::new(1);
    /// `net.inet.udp.maxdgram`, `net.inet.udp.recvspace`:
    /// `40 * (1024 + sizeof(struct sockaddr_in6))`.
    pub static UDP_SENDSPACE: AtomicU64 = AtomicU64::new(9216);
    pub static UDP_RECVSPACE: AtomicU64 = AtomicU64::new(40 * (1024 + 28));
    /// `kern.ipc.somaxconn`.
    pub static SOMAXCONN: AtomicI32 = AtomicI32::new(128);
}

/// The clock `TIME_WAIT` and the timestamps run on (nanoseconds, any
/// epoch), the random source of ephemeral ports, the time of day
/// (nanoseconds since the epoch, for ICMP timestamps), and the kernel's
/// log (`log(9)`); the kernel sets them at boot.
pub struct Hooks {
    pub now: fn() -> u64,
    pub random: fn() -> u32,
    pub realtime: fn() -> u64,
    pub log: fn(&str),
    /// The current jail's host name (IPv6's node information group).
    pub hostname: fn() -> alloc::string::String,
    /// Wakes the IPv6 timer thread: a timer is due sooner than it
    /// planned ([`nd6::next_deadline`]).
    pub timer_kick: fn(),
}

impl core::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Hooks").finish_non_exhaustive()
    }
}

/// The default clock: a counter, which tests move on to fire timers.
static DEFAULT_CLOCK: AtomicU64 = AtomicU64::new(0);

fn default_now() -> u64 {
    // Relaxed: a counter.
    DEFAULT_CLOCK.fetch_add(1, Ordering::Relaxed)
}

/// Moves the default clock on by `ns` in steps of 50 ms, running the
/// protocols' timers due at each, as the timer thread would.
#[cfg(test)]
pub(crate) fn advance(ns: u64) {
    let mut left = ns;
    while left > 0 {
        let step = left.min(50_000_000);
        // Relaxed: a counter.
        DEFAULT_CLOCK.fetch_add(step, Ordering::Relaxed);
        run_timers(now());
        left -= step;
    }
}

/// When the protocols' timers (IPv6's, TCP's) next need to run
/// (nanoseconds of the protocols' clock), `u64::MAX` for never.
#[must_use]
pub fn next_deadline() -> u64 {
    nd6::next_deadline().min(tcp::next_deadline())
}

/// Runs every timer due at `now`; returns when they next need to run.
pub fn run_timers(now: u64) -> u64 {
    nd6::run_timers(now).min(tcp::run_timers(now))
}

fn default_random() -> u32 {
    static X: AtomicU32 = AtomicU32::new(0x2545_f491);
    // Relaxed: a counter; xorshift on its value.
    let mut x = X.fetch_add(0x9e37_79b9, Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 17;
    x ^ (x << 5)
}

fn default_realtime() -> u64 {
    0
}

fn default_log(_: &str) {}

fn default_hostname() -> alloc::string::String {
    alloc::string::String::new()
}

fn default_timer_kick() {}

static DEFAULT_HOOKS: Hooks = Hooks {
    now: default_now,
    random: default_random,
    realtime: default_realtime,
    log: default_log,
    hostname: default_hostname,
    timer_kick: default_timer_kick,
};

/// Set once at start-up and read without a lock on every packet, as
/// FreeBSD calls its clock and `arc4random` directly.
static HOOKS: sync::Once<Hooks> = sync::Once::new();

fn hooks() -> &'static Hooks {
    HOOKS.get().unwrap_or(&DEFAULT_HOOKS)
}

/// Installs the kernel's clock and random source (once; a second call is
/// ignored).
pub fn set_hooks(h: Hooks) {
    let _ = HOOKS.set(h);
}

pub(crate) fn now() -> u64 {
    (hooks().now)()
}

pub(crate) fn random() -> u32 {
    (hooks().random)()
}

pub(crate) fn realtime() -> u64 {
    (hooks().realtime)()
}

pub(crate) fn log(msg: &str) {
    (hooks().log)(msg);
}

pub(crate) fn hostname() -> alloc::string::String {
    (hooks().hostname)()
}

pub(crate) fn timer_kick() {
    (hooks().timer_kick)();
}

/// Registers IPv4's and IPv6's input with `netisr`, and IPv6's hooks
/// with the interface layer.
pub fn init() {
    net::netisr::register(net::netisr::Proto::Ip, ip::input);
    net::netisr::register(net::netisr::Proto::Ipv6, ip6::input);
    net::lro::set_forwarding_hook(|v| state::on(&state::of(v).conf.forwarding));
    net::set_in6_hooks(net::In6Hooks {
        resolve: nd6::resolve,
        ifa_added: nd6::ifa_added,
        ifa_removed: nd6::ifa_removed,
        if_up: nd6::if_up,
        if_detach: nd6::if_detach,
        proxy: nd6::proxy,
    });
}

/// `MSIZE`, `MCLBYTES`, `MLEN`, `MINCLSIZE`: what a buffer charges its
/// memory count per mbuf.
const MSIZE: u32 = 256;
const MCLBYTES: u32 = 2048;
const MJUMPAGESIZE: u32 = 4096;
const MINCLSIZE: u32 = 169;
/// `sb_efficiency`, `sb_max` (`kern.ipc.maxsockbuf`) and `sb_max_adj`.
const SB_EFFICIENCY: u32 = 8;
const SB_MAX: u32 = 8 * 1024 * 1024;
#[allow(clippy::cast_possible_truncation, reason = "the quotient fits")]
const SB_MAX_ADJ: u32 = (SB_MAX as u64 * MCLBYTES as u64 / (MSIZE + MCLBYTES) as u64) as u32;

/// The memory `len` bytes of data take in mbufs (`m_uiotombuf`'s
/// clusters, each with its header).
pub(crate) fn mbuf_cost(len: usize) -> u32 {
    let mut left = u32::try_from(len).unwrap_or(u32::MAX);
    let mut cost = 0u32;
    loop {
        let (room, ext) = if left > MCLBYTES {
            (MJUMPAGESIZE, MJUMPAGESIZE)
        } else if left >= MINCLSIZE {
            (MCLBYTES, MCLBYTES)
        } else {
            (224, 0)
        };
        cost = cost.saturating_add(MSIZE + ext);
        left = left.saturating_sub(room);
        if left == 0 {
            return cost;
        }
    }
}

/// A socket buffer's limits and counts (`struct sockbuf`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Sb {
    pub(crate) hiwat: u32,
    pub(crate) lowat: u32,
    pub(crate) mbmax: u32,
    /// Timeout of a wait on it, ns; 0 for none.
    pub(crate) timeo: u64,
    /// Bytes held (`sb_ccc`) and their memory (`sb_mbcnt`).
    pub(crate) cc: u32,
    pub(crate) mbcnt: u32,
    /// `SBS_CANTRCVMORE` (receive) or `SBS_CANTSENDMORE` (send).
    pub(crate) cant: bool,
    /// `SB_AUTOSIZE`: TCP may grow it.
    pub(crate) auto: bool,
    /// `SB_AUTOLOWAT`: `sendfile` may raise the low-water mark.
    pub(crate) autolowat: bool,
}

impl Sb {
    /// `sbreserve_locked`.
    pub(crate) fn reserve(&mut self, cc: u32) -> bool {
        if cc > SB_MAX_ADJ {
            return false;
        }
        self.hiwat = cc;
        self.mbmax = cc.saturating_mul(SB_EFFICIENCY).min(SB_MAX);
        if self.lowat > self.hiwat {
            self.lowat = self.hiwat;
        }
        true
    }

    /// `sbspace`.
    pub(crate) fn space(&self) -> u32 {
        let bytes = self.hiwat.saturating_sub(self.cc);
        let mem = self.mbmax.saturating_sub(self.mbcnt);
        bytes.min(mem)
    }
}

/// `IPPROTO_IP` and `IPPROTO_IPV6` state a socket keeps outside its PCB.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IpOpts {
    pub(crate) ttl: u8,
    pub(crate) tos: u8,
    pub(crate) minttl: u8,
    pub(crate) mttl: u8,
    pub(crate) mloop: u8,
    pub(crate) mif: [u8; 4],
    /// `in6p_hops`: -1 for the default.
    pub(crate) hops: i16,
    pub(crate) mhops: i16,
    pub(crate) mloop6: u8,
    pub(crate) mif6: u32,
    pub(crate) tclass: i16,
    pub(crate) prefer_tempaddr: i32,
    /// `IP_VLAN_PCP` (`INP_2PCP_SET` and its value); -1 for none.
    pub(crate) pcp: i8,
    /// `inp_flowid` and `inp_flowtype` (`IP_FLOWID`, `IP_FLOWTYPE`).
    pub(crate) flowid: u32,
    pub(crate) flowtype: u32,
    /// `in6p_cksum` (`IPV6_CHECKSUM`): where a raw IPv6 socket's checksum
    /// goes, -1 for none.
    pub(crate) cksum6: i32,
    /// `in6p_icmp6filt` (`ICMP6_FILTER`): the ICMPv6 types a raw ICMPv6
    /// socket passes, a bit each.
    pub(crate) icmp6filt: [u32; 8],
    /// The sticky packet options (`in6p_outputopts`): `IPV6_PKTINFO`'s
    /// address and interface, `IPV6_HOPLIMIT`, `IPV6_NEXTHOP`, and
    /// `IPV6_USE_MIN_MTU`.
    pub(crate) pktinfo6: Option<([u8; 16], u32)>,
    pub(crate) hlim6: i16,
    pub(crate) nexthop6: Option<[u8; 16]>,
    pub(crate) minmtu6: i8,
}

impl IpOpts {
    fn new() -> Self {
        Self {
            ttl: u8::try_from(tune::IP_TTL.load(Ordering::Relaxed)).unwrap_or(64),
            tos: 0,
            minttl: 0,
            mttl: 1,
            mloop: 1,
            mif: [0; 4],
            hops: -1,
            mhops: 1,
            mloop6: 1,
            mif6: 0,
            tclass: -1,
            prefer_tempaddr: -1,
            pcp: -1,
            flowid: 0,
            flowtype: 0,
            cksum6: -1,
            icmp6filt: [u32::MAX; 8],
            pktinfo6: None,
            hlim6: -1,
            nexthop6: None,
            minmtu6: -1,
        }
    }
}

impl Inner {
    /// `sbreserve_locked` for one buffer, with its size added to the user's total (`chgsbsize`):
    /// `limited` holds a rise to the caller's `RLIMIT_SBSIZE`.
    pub(crate) fn reserve_sb(&mut self, send: bool, cc: u32, limited: bool) -> bool {
        let sb = if send { &mut self.snd } else { &mut self.rcv };
        if cc > SB_MAX_ADJ {
            return false;
        }
        if let Some(m) = &self.sbmeter {
            let diff = i64::from(cc) - i64::from(sb.hiwat);
            if diff != 0 && !m.change(diff, limited && diff > 0) {
                return false;
            }
        }
        sb.reserve(cc)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(m) = self.sbmeter.take() {
            m.change(
                -(i64::from(self.snd.hiwat) + i64::from(self.rcv.hiwat)),
                false,
            );
        }
    }
}

#[derive(Debug)]
pub(crate) struct Inner {
    /// Where the buffers' sizes are added up: their creator's user's total.
    pub(crate) sbmeter: Option<Arc<dyn sync::meter::Meter>>,
    /// `so_state` (`SS_*`).
    pub(crate) state: i16,
    pub(crate) error: Option<Errno>,
    pub(crate) linger: i32,
    pub(crate) rcv: Sb,
    pub(crate) snd: Sb,
    pub(crate) ip: IpOpts,
    /// A UDP socket's received datagrams.
    pub(crate) dgrams: VecDeque<udp::Dgram>,
    /// A TCP socket's received bytes and the ones not yet acknowledged.
    pub(crate) stream: mbuf::Chain,
    pub(crate) sndq: mbuf::Chain,
    pub(crate) tcp: Option<alloc::boxed::Box<tcp::Tcb>>,
    pub(crate) user_cookie: u32,
    pub(crate) ts_clock: i32,
    /// The splice this socket is the source of (`so_splice`), and the
    /// one it is the sink of (`so_splice_back`).
    pub(crate) splice: Option<Arc<splice::Splice>>,
    pub(crate) splice_back: Option<Arc<splice::Splice>>,
    /// The IPv4 groups it joined, with their interfaces
    /// (`imo_membership`).
    pub(crate) groups: Vec<([u8; 4], u16)>,
    /// The IPv6 groups it joined (`im6o_membership`).
    pub(crate) groups6: Vec<([u8; 16], u16)>,
    /// A sending TLS session's sizes (`so_snd.sb_tls_info`); the session
    /// is [`Socket::tls_tx`].
    pub(crate) tls_tx: Option<::ktls::Layout>,
    /// A receiving TLS session (`so_rcv.sb_tls_info`).
    pub(crate) tls_rx: Option<alloc::boxed::Box<tls::Rx>>,
    /// A datagram socket's way out as the last send found it
    /// (`inp_route`); a send takes it for as long as it sends.
    pub(crate) txroute: Option<ip::TxRoute>,
}

/// An internet socket (FreeBSD's `struct socket` with its `inpcb` and,
/// for TCP, `tcpcb`).
pub struct Socket {
    /// The VNET it was made in (`so_vnet`).
    pub vnet: Arc<Vnet>,
    pub family: Family,
    pub proto: Proto,
    /// Its PCB in its protocol's table.
    pub id: u64,
    /// `so_options` (`SO_*` bits), read by other sockets' binds.
    pub(crate) options: AtomicI32,
    pub(crate) inner: PreemptLock<Inner>,
    /// Readers and accepters (`so_rdsel`), and writers (`so_wrsel`).
    pub rd: Notify,
    pub wr: Notify,
    /// `SB_SPLICED` on either buffer ([`splice::RCV`], [`splice::SND`]),
    /// for the wakeups to look at without the lock.
    pub(crate) spliced: core::sync::atomic::AtomicU8,
    /// Bytes spliced from it since its last splice (`so_splice_sent`).
    pub(crate) splice_sent: AtomicU64,
    /// When its TCP timer is queued for (ns), `u64::MAX` if not: the
    /// timer queue's entry, written under its lock, read without.
    pub(crate) timer_at: core::sync::atomic::AtomicU64,
    /// That entry's handle in the timer wheel ([`wheel::NONE`] if none),
    /// under the queue's lock.
    pub(crate) timer_node: core::sync::atomic::AtomicU32,
    /// The sides ([`side`]) whose wakeup waits for a receive batch's
    /// flush ([`Socket::wake_soon`]).
    pub(crate) wake_owed: core::sync::atomic::AtomicU8,
    /// Its sending TLS session; taken before [`Socket::inner`].
    pub(crate) tls_tx: sync::PreemptLock<Option<::ktls::Tx>>,
}

impl core::fmt::Debug for Socket {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Socket")
            .field("family", &self.family)
            .field("proto", &self.proto)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Socket {
    /// A new socket in the system's VNET.
    #[must_use]
    pub fn new(family: Family, proto: Proto, cred: &Cred) -> Arc<Self> {
        Self::new_in(net::vnet0(), family, proto, cred)
    }

    /// A new socket in `vnet` (`socreate` with `udp_attach` or
    /// `tcp_usr_attach`, the creator's VNET as `so_vnet`): its buffers
    /// reserved, its PCB in the table, unbound.
    #[must_use]
    pub fn new_in(vnet: &Arc<Vnet>, family: Family, proto: Proto, cred: &Cred) -> Arc<Self> {
        let so = Self::build(vnet, family, proto, cred);
        so.attach_meter(cred.sbmeter.clone(), false);
        so
    }

    /// `socreate`: [`Socket::new_in`], holding the buffers to the caller's `RLIMIT_SBSIZE`.
    ///
    /// # Errors
    ///
    /// `ENOBUFS` if the user's socket buffers would pass the limit.
    pub fn try_new_in(
        vnet: &Arc<Vnet>,
        family: Family,
        proto: Proto,
        cred: &Cred,
    ) -> Result<Arc<Self>, Errno> {
        let so = Self::build(vnet, family, proto, cred);
        if so.attach_meter(cred.sbmeter.clone(), true) {
            Ok(so)
        } else {
            Err(Errno::ENOBUFS)
        }
    }

    /// Adds the buffers' sizes to `meter`'s total (`soreserve`'s `chgsbsize`), which then
    /// follows them: false, with nothing charged, if `limited` and the total would pass the limit.
    pub(crate) fn attach_meter(
        &self,
        meter: Option<Arc<dyn sync::meter::Meter>>,
        limited: bool,
    ) -> bool {
        let Some(m) = meter else {
            return true;
        };
        let mut i = self.inner.lock();
        if !m.change(i64::from(i.rcv.hiwat) + i64::from(i.snd.hiwat), limited) {
            return false;
        }
        i.sbmeter = Some(m);
        true
    }

    fn build(vnet: &Arc<Vnet>, family: Family, proto: Proto, cred: &Cred) -> Arc<Self> {
        let (send, recv) = match proto {
            Proto::Raw(_) => (
                raw::SENDSPACE.load(Ordering::Relaxed),
                raw::RECVSPACE.load(Ordering::Relaxed),
            ),
            Proto::Udp => (
                tune::UDP_SENDSPACE.load(Ordering::Relaxed),
                tune::UDP_RECVSPACE.load(Ordering::Relaxed),
            ),
            Proto::Tcp => {
                let st = state::of(vnet);
                (
                    u64::try_from(::tcp::get(&st.tcp.conf.sendspace)).unwrap_or(0),
                    u64::try_from(::tcp::get(&st.tcp.conf.recvspace)).unwrap_or(0),
                )
            }
        };
        let mut rcv = Sb::default();
        let mut snd = Sb::default();
        rcv.reserve(u32::try_from(recv).unwrap_or(u32::MAX));
        let so_flow = (proto == Proto::Udp).then(udp::next_flowid);
        snd.reserve(u32::try_from(send).unwrap_or(u32::MAX));
        rcv.lowat = 1;
        snd.lowat = MCLBYTES.min(snd.hiwat);
        if proto == Proto::Tcp {
            // `tcp_usr_attach`: TCP's buffers grow with the connection.
            let st = state::of(vnet);
            rcv.auto = ::tcp::on(&st.tcp.conf.recvbuf_auto);
            snd.auto = ::tcp::on(&st.tcp.conf.sendbuf_auto);
            snd.autolowat = true;
        }
        let so = Self::with_buffers(vnet, family, proto, cred, rcv, snd);
        if let Some(f) = so_flow {
            let mut i = so.inner.lock();
            i.ip.flowid = f;
            i.ip.flowtype = udp::HASHTYPE_OPAQUE;
        }
        so
    }

    pub(crate) fn with_buffers(
        vnet: &Arc<Vnet>,
        family: Family,
        proto: Proto,
        cred: &Cred,
        rcv: Sb,
        snd: Sb,
    ) -> Arc<Self> {
        Self::with_pcb(vnet, family, proto, cred, rcv, snd, |_| {})
    }

    /// [`Socket::with_buffers`], with `init` run on its PCB as it goes
    /// into the table ([`pcb::Table::alloc_with`]).
    pub(crate) fn with_pcb(
        vnet: &Arc<Vnet>,
        family: Family,
        proto: Proto,
        cred: &Cred,
        rcv: Sb,
        snd: Sb,
        init: impl FnOnce(&mut pcb::Pcb),
    ) -> Arc<Self> {
        let table = pcb::table(proto);
        let id = pcb::reserve_id();
        let so = Arc::new(Self {
            vnet: Arc::clone(vnet),
            family,
            proto,
            id,
            options: AtomicI32::new(0),
            inner: PreemptLock::new(Inner {
                sbmeter: None,
                state: 0,
                error: None,
                linger: 0,
                rcv,
                snd,
                ip: IpOpts::new(),
                dgrams: VecDeque::new(),
                stream: mbuf::Chain::default(),
                sndq: mbuf::Chain::default(),
                tcp: (proto == Proto::Tcp)
                    .then(|| alloc::boxed::Box::new(tcp::Tcb::new(vnet, family))),
                user_cookie: 0,
                ts_clock: 0,
                splice: None,
                splice_back: None,
                groups: Vec::new(),
                groups6: Vec::new(),
                tls_tx: None,
                tls_rx: None,
                txroute: None,
            }),
            rd: Notify::new(),
            wr: Notify::new(),
            spliced: core::sync::atomic::AtomicU8::new(0),
            splice_sent: AtomicU64::new(0),
            timer_at: core::sync::atomic::AtomicU64::new(u64::MAX),
            timer_node: core::sync::atomic::AtomicU32::new(wheel::NONE),
            wake_owed: core::sync::atomic::AtomicU8::new(0),
            tls_tx: sync::PreemptLock::new(None),
        });
        table
            .lock()
            .alloc_with(&so, cred.uid, cred.jail.clone(), init);
        so
    }

    /// `so_options`.
    pub fn so_options(&self) -> i32 {
        // Relaxed: a word other binds read as FreeBSD's `atomic_load_int`.
        self.options.load(Ordering::Relaxed)
    }

    /// Wakes readers and writers (`sorwakeup`, `sowwakeup`); a spliced
    /// buffer's wakeup is its splice's work instead.
    pub(crate) fn wake(&self) {
        self.wake_sides(side::RD | side::WR);
    }

    /// [`Socket::wake`] of the readers ([`side::RD`]), the writers
    /// ([`side::WR`]), or both.
    fn wake_sides(&self, sides: u8) {
        // Relaxed: set under the socket's lock, which whoever changed the
        // buffer this wakeup is for has taken since.
        let spliced = self.spliced.load(Ordering::Relaxed);
        if sides & side::RD != 0 && spliced & splice::RCV == 0 {
            self.rd.notify(0);
        }
        if sides & side::WR != 0 && spliced & splice::SND == 0 {
            self.wr.notify(0);
        }
        if spliced != 0 {
            self.splice_wake();
        }
    }

    /// [`Socket::wake_sides`] for a segment's or datagram's arrival: at
    /// the flush point of the receive batch running on this CPU, if one
    /// is (`net::defer`), once however many arrive; now otherwise.
    /// Nothing if nobody waits.
    pub(crate) fn wake_soon(self: &Arc<Self>, sides: u8) {
        if (sides & side::RD == 0 || !self.rd.armed())
            && (sides & side::WR == 0 || !self.wr.armed())
            && self.spliced.load(Ordering::Relaxed) == 0
        {
            return;
        }
        if !net::defer::active() {
            self.wake_sides(sides);
            return;
        }
        // AcqRel pairs with the swap in `run`: the flush that takes the
        // sides sees what the batch did before it. Already owed: the
        // flush to come does these too.
        if self.wake_owed.fetch_or(sides, Ordering::AcqRel) != 0 {
            return;
        }
        if net::defer::defer(Arc::clone(self) as Arc<dyn net::defer::Deferred>).is_err() {
            let owed = self.wake_owed.swap(0, Ordering::AcqRel);
            self.wake_sides(owed | sides);
        }
    }

    /// Whether it is listening (`SOLISTENING`).
    pub fn is_listening(&self) -> bool {
        self.inner
            .lock()
            .tcp
            .as_ref()
            .is_some_and(|t| t.listen.is_some())
    }

    /// Whether it is connected (`SS_ISCONNECTED`).
    pub fn is_connected(&self) -> bool {
        self.inner.lock().state & ss::ISCONNECTED != 0
    }

    /// Whether `SO_NOSIGPIPE` is set.
    pub fn nosigpipe(&self) -> bool {
        self.so_options() & abi::socket::SO_NOSIGPIPE != 0
    }

    /// The timeouts of waits to send and to receive, ns (0: none).
    pub fn timeouts(&self) -> (u64, u64) {
        let i = self.inner.lock();
        (i.snd.timeo, i.rcv.timeo)
    }

    /// Its send buffer's size (`st_blksize`).
    pub fn snd_hiwat(&self) -> u32 {
        self.inner.lock().snd.hiwat
    }

    /// Bytes waiting to be read (`FIONREAD`): a stream's bytes, or every
    /// datagram's.
    pub fn nread(&self) -> usize {
        let i = self.inner.lock();
        match self.proto {
            Proto::Tcp => i.stream.len(),
            Proto::Udp | Proto::Raw(_) => i.dgrams.iter().map(|d| d.data.len()).sum(),
        }
    }

    /// Bytes in its send buffer (`FIONWRITE`).
    pub fn nwrite(&self) -> usize {
        self.inner.lock().sndq.len()
    }

    /// Room in its send buffer (`FIONSPACE`).
    pub fn send_space(&self) -> usize {
        self.inner.lock().snd.space() as usize
    }

    /// `soo_stat`'s permission bits: whether it can still be read and
    /// written (a listening socket, neither).
    pub fn stat_rw(&self) -> (bool, bool) {
        let i = self.inner.lock();
        if i.tcp.as_ref().is_some_and(|t| t.listen.is_some()) {
            return (false, false);
        }
        (!i.rcv.cant || i.rcv.cc > 0, !i.snd.cant)
    }

    /// Takes its pending error (`SO_ERROR`).
    pub fn take_error(&self) -> Option<Errno> {
        self.inner.lock().error.take()
    }

    /// Its name (`in_getsockaddr`, `in6_mapped_sockaddr`): the bound
    /// address and port, wildcard and 0 before bind.
    pub fn sockname(&self) -> Sockaddr {
        pcb::table(self.proto).lock().sockname(self)
    }

    /// Its peer's name (`in_getpeeraddr`, `in6_mapped_peeraddr`).
    ///
    /// # Errors
    ///
    /// `ENOTCONN` if it is not connected.
    pub fn peername(&self) -> Result<Sockaddr, Errno> {
        if self.inner.lock().state & ss::ISCONNECTED == 0 {
            return Err(Errno::ENOTCONN);
        }
        pcb::table(self.proto).lock().peername(self)
    }

    /// `bind` (`udp_bind`, `udp6_bind`, `tcp_usr_bind`, `tcp6_usr_bind`)
    /// to the address in `raw`.
    ///
    /// # Errors
    ///
    /// `EINVAL` if bound already or `raw` is malformed; `EAFNOSUPPORT`
    /// for another family or a multicast address on TCP;
    /// `EADDRNOTAVAIL` for an address not local; `EACCES` for a reserved
    /// port without privilege; `EADDRINUSE`.
    pub fn bind(&self, raw: &[u8], cred: &Cred) -> Result<(), Errno> {
        if self.proto == Proto::Tcp && self.inner.lock().tcp.as_ref().is_some_and(|t| t.dropped) {
            return Err(Errno::EINVAL);
        }
        if let Proto::Raw(_) = self.proto {
            return match self.family {
                Family::Inet => self.raw_bind(raw, cred),
                Family::Inet6 => self.raw6_bind(raw, cred),
            };
        }
        let sa = match self.family {
            Family::Inet => addr::parse_in(raw, true)?,
            Family::Inet6 => addr::parse_in6(raw)?,
        };
        pcb::table(self.proto)
            .lock()
            .bind(self, &sa, cred, self.so_options())
    }

    /// The last descriptor closed (`soclose`): what each protocol does,
    /// then its buffers' contents go.
    pub fn close(self: &Arc<Self>) {
        // Relaxed: as in `wake`.
        if self.spliced.load(Ordering::Relaxed) != 0 {
            self.splice_close();
        }
        self.leave_groups();
        match self.proto {
            Proto::Udp => self.udp_close(),
            Proto::Tcp => self.tcp_close(),
            Proto::Raw(_) => self.raw_close(),
        }
        self.rd.clear();
        self.wr.clear();
    }

    /// `shutdown`.
    ///
    /// # Errors
    ///
    /// `ENOTCONN` unconnected (a UDP socket still shuts down).
    pub fn shutdown(self: &Arc<Self>, how: i32) -> Result<(), Errno> {
        match self.proto {
            Proto::Udp => self.udp_shutdown(how),
            Proto::Tcp => self.tcp_shutdown(how),
            Proto::Raw(_) => self.raw_shutdown(how),
        }
    }

    /// `connect` to the address in `raw`; for TCP, `nonblock` returns
    /// `EINPROGRESS` while the connection is made, as FreeBSD's does
    /// before its handshake ends.
    ///
    /// # Errors
    ///
    /// Each protocol's (`EISCONN`, `EALREADY`, `EAFNOSUPPORT`,
    /// `EINVAL`, `ENETUNREACH`, `EADDRINUSE`, `ECONNREFUSED`, ...).
    pub fn connect(self: &Arc<Self>, raw: &[u8], cred: &Cred, nonblock: bool) -> Result<(), Errno> {
        match self.proto {
            Proto::Udp => self.udp_connect(raw, cred),
            Proto::Tcp => self.tcp_connect(raw, cred, nonblock),
            Proto::Raw(_) if self.family == Family::Inet6 => self.raw6_connect(raw),
            Proto::Raw(_) => self.raw_connect(raw),
        }
    }

    /// The flags `recvmsg` reports about addresses (`MSG_*`) do not
    /// apply; this returns what `getsockopt(SO_TYPE)` would.
    #[must_use]
    pub fn sock_type(&self) -> u32 {
        self.proto.sock_type()
    }

    /// Process information (`soo_fill_kinfo`): send and receive queue
    /// bytes, and the PCB's identity.
    #[must_use]
    pub fn queues(&self) -> (u32, u32) {
        let i = self.inner.lock();
        (u32::try_from(i.sndq.len()).unwrap_or(u32::MAX), i.rcv.cc)
    }
}

/// An internet socket's local and foreign names, for `kinfo_file`.
#[must_use]
pub fn names(so: &Socket) -> (Vec<u8>, Vec<u8>) {
    let t = pcb::table(so.proto).lock();
    let local = t.sockname(so).encode();
    let peer = t.peer_any(so).encode();
    (local, peer)
}

/// A socket's sides to wake ([`Socket::wake_soon`]).
pub(crate) mod side {
    /// Its readers (`so_rdsel`, `so_rcv`).
    pub(crate) const RD: u8 = 1;
    /// Its writers (`so_wrsel`, `so_snd`).
    pub(crate) const WR: u8 = 2;
}

impl net::defer::Deferred for Socket {
    fn run(&self) {
        // Taken first: a wakeup owed after this one is owed anew.
        let sides = self.wake_owed.swap(0, Ordering::AcqRel);
        if sides != 0 {
            self.wake_sides(sides);
        }
    }
}
