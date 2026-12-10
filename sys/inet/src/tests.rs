// SPDX-License-Identifier: BSD-2-Clause
//! Host tests: FreeBSD's loopback UDP and TCP behavior, case by case.
//!
//! The tables are global, as the kernel's are; each test takes a lock
//! and uses its own ports, so tests run one at a time.

use alloc::sync::Arc;
use std::sync::Mutex;

use abi::errno::Errno;
use abi::inet::{IPPROTO_IPV6, ipv6};
use abi::socket::{
    SHUT_WR, SO_ACCEPTFILTER, SO_LINGER, SO_OOBINLINE, SO_REUSEADDR, SO_REUSEPORT, SO_SNDLOWAT,
    SOL_SOCKET,
};

use crate::addr::{self, In6, LOOPBACK6, Sockaddr, sockaddr_in, sockaddr_in6, v4mapped};
use crate::ifnet;
use crate::pcb::{TCB, UDB};
use crate::{Cred, Family, Proto, Socket, Tstate};

static LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn setup() -> std::sync::MutexGuard<'static, ()> {
    let g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    net::init();
    crate::init();
    // Uptime from the protocols' clock, which tests move on.
    net::set_uptime(|| {
        crate::DEFAULT_CLOCK.load(core::sync::atomic::Ordering::Relaxed) / 1_000_000_000
    });
    // The time of day, far from the uptime so that mixing them shows.
    net::set_realtime(|| 1_700_000_000 + i64::try_from(net::uptime()).unwrap_or(0));
    // A test that failed may have left these set.
    HELD.store(0, core::sync::atomic::Ordering::Relaxed);
    OWED.store(false, core::sync::atomic::Ordering::Relaxed);
    RUNNING.store(false, core::sync::atomic::Ordering::Relaxed);
    // The `netisr` thread's work, done as soon as there is some and no
    // connection's lock is held (a segment goes out under its socket's
    // lock, and its answer must not come back in under it).
    net::netisr::set_kick(|| {
        if HELD.load(core::sync::atomic::Ordering::Relaxed) > 0 {
            OWED.store(true, core::sync::atomic::Ordering::Relaxed);
        } else {
            netisr();
        }
    });
    ifnet::configure_loopback(&mut net().lock(), 0);
    g
}

/// Connections' locks held now (one test runs at a time), and whether
/// the `netisr` work waits for them.
static HELD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static OWED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static RUNNING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The `netisr` thread's loop, one at a time as there is one thread: work
/// queued by the work it does waits its turn behind what is already
/// queued, so segments arrive in the order they were sent.
fn netisr() {
    use core::sync::atomic::Ordering::Relaxed;
    if RUNNING.swap(true, Relaxed) {
        return;
    }
    while net::Vnet::all()
        .iter()
        .map(net::netisr::drain)
        .sum::<usize>()
        > 0
    {}
    RUNNING.store(false, Relaxed);
}

/// A connection's lock is about to be taken; when this is dropped it has
/// been let go, and the `netisr` work that waited is done.
pub(crate) struct Held;

pub(crate) fn held() -> Held {
    HELD.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    Held
}

impl Drop for Held {
    fn drop(&mut self) {
        use core::sync::atomic::Ordering::Relaxed;
        if HELD.fetch_sub(1, Relaxed) == 1 && OWED.swap(false, Relaxed) {
            netisr();
        }
    }
}

/// One written buffer of netlink requests to `vnet`.
pub(crate) fn nl_handle(
    ctx: &crate::netlink::Ctx,
    vnet: &Arc<net::Vnet>,
    packet: &[u8],
    now_s: u64,
) -> alloc::vec::Vec<u8> {
    let clone = net::clone::Ctx {
        now: 0,
        hostuuid: alloc::string::String::new(),
        jail: alloc::string::String::new(),
        random: [0; 12],
    };
    let links = crate::netlink::Links {
        vnet,
        clone: &clone,
    };
    crate::netlink::handle(ctx, &links, packet, now_s)
}

/// The system VNET's interfaces and routes.
fn net() -> &'static net::announce::NetLock {
    &net::vnet0().net
}

fn user() -> Cred {
    Cred {
        uid: 1001,
        ..Cred::default()
    }
}

fn root() -> Cred {
    Cred::root()
}

const LO: [u8; 4] = [127, 0, 0, 1];

fn udp4() -> Arc<Socket> {
    Socket::new(Family::Inet, Proto::Udp, &user())
}

fn tcp4() -> Arc<Socket> {
    Socket::new(Family::Inet, Proto::Tcp, &user())
}

fn set_int(s: &Arc<Socket>, level: i32, name: i32, v: i32) {
    s.setopt(level, name, &v.to_ne_bytes(), &user()).unwrap();
}

#[test]
fn lo0_has_its_addresses_and_routes() {
    let _g = setup();
    let n = net().lock();
    let lo = n.by_name(b"lo0").unwrap();
    assert_eq!(lo.index, 1);
    assert!(lo.flags & abi::net::iff::UP != 0);
    let addrs: std::vec::Vec<_> = lo.addrs.iter().map(|a| (a.family, a.plen)).collect();
    assert_eq!(
        addrs,
        [(Family::Inet, 8), (Family::Inet6, 128), (Family::Inet6, 64)]
    );
    assert!(n.is_local(Family::Inet, &addr::from_v4(LO), 0));
    assert!(!n.is_local(Family::Inet, &addr::from_v4([127, 0, 0, 2]), 0));
    // 127.0.0.1 is a host route; 127.0.0.2 has none.
    assert!(n.lookup(Family::Inet, &addr::from_v4(LO)).is_ok());
    assert!(
        n.lookup(Family::Inet, &addr::from_v4([127, 0, 0, 2]))
            .is_err()
    );
    assert!(n.lookup(Family::Inet6, &LOOPBACK6).is_ok());
}

#[test]
fn udp_bind_send_receive() {
    let _g = setup();
    let a = udp4();
    let b = udp4();
    b.bind(&sockaddr_in(LO, 20001), &user()).unwrap();
    assert_eq!(b.sockname(), Sockaddr::v4(LO, 20001));
    let n = a
        .send_dgram(b"hello", Some(&sockaddr_in(LO, 20001)), &user())
        .unwrap();
    assert_eq!(n, 5);
    // The sender got an ephemeral port from the default range.
    let from = a.sockname();
    assert!((10000..=65535).contains(&from.port));
    let r = b.recv_dgram(100, false).unwrap();
    assert_eq!(r.data, b"hello");
    assert_eq!(r.from, Some(Sockaddr::v4(LO, from.port)));
    assert_eq!(b.recv_dgram(100, false).unwrap_err(), Errno::EAGAIN);
    // Truncation.
    a.send_dgram(b"0123456789", Some(&sockaddr_in(LO, 20001)), &user())
        .unwrap();
    let r = b.recv_dgram(4, false).unwrap();
    assert_eq!(r.data, b"0123");
    assert_eq!(r.full, 10);
    assert!(r.flags & abi::socket::MSG_TRUNC != 0);
    a.close();
    b.close();
}

#[test]
fn udp_bind_conflicts_and_reuse() {
    let _g = setup();
    let a = udp4();
    let b = udp4();
    a.bind(&sockaddr_in([0; 4], 20010), &user()).unwrap();
    assert_eq!(
        b.bind(&sockaddr_in(LO, 20010), &user()),
        Err(Errno::EADDRINUSE)
    );
    // Bound twice is EINVAL.
    assert_eq!(a.bind(&sockaddr_in(LO, 20011), &user()), Err(Errno::EINVAL));
    // Not a local address.
    assert_eq!(
        b.bind(&sockaddr_in([10, 0, 0, 1], 20012), &user()),
        Err(Errno::EADDRNOTAVAIL)
    );
    // A reserved port needs privilege.
    assert_eq!(b.bind(&sockaddr_in(LO, 514), &user()), Err(Errno::EACCES));
    let c = Socket::new(Family::Inet, Proto::Udp, &root());
    c.bind(&sockaddr_in([0; 4], 514), &root()).unwrap();
    // SO_REUSEPORT on both shares a port.
    let d = udp4();
    let e = udp4();
    set_int(&d, SOL_SOCKET, SO_REUSEPORT, 1);
    set_int(&e, SOL_SOCKET, SO_REUSEPORT, 1);
    d.bind(&sockaddr_in(LO, 20013), &user()).unwrap();
    e.bind(&sockaddr_in(LO, 20013), &user()).unwrap();
    for s in [a, b, c, d, e] {
        s.close();
    }
}

#[test]
fn udp_connected_gets_econnrefused() {
    let _g = setup();
    let a = udp4();
    a.connect(&sockaddr_in(LO, 20020), &user(), false).unwrap();
    assert!(a.is_connected());
    assert_eq!(a.send_dgram(b"x", None, &user()), Ok(1));
    // The ICMP port unreachable shows on the next call.
    assert_eq!(a.recv_dgram(10, false).unwrap_err(), Errno::ECONNREFUSED);
    assert_eq!(a.recv_dgram(10, false).unwrap_err(), Errno::EAGAIN);
    // Sending to an address while connected.
    assert_eq!(
        a.send_dgram(b"x", Some(&sockaddr_in(LO, 1)), &user()),
        Err(Errno::EISCONN)
    );
    // Unconnected without an address.
    let b = udp4();
    assert_eq!(b.send_dgram(b"x", None, &user()), Err(Errno::EDESTADDRREQ));
    // No route.
    assert_eq!(
        b.send_dgram(b"x", Some(&sockaddr_in([10, 1, 1, 1], 9)), &user()),
        Err(Errno::ENETUNREACH)
    );
    a.close();
    b.close();
}

#[test]
fn udp_v6_and_mapped() {
    let _g = setup();
    let six = Socket::new(Family::Inet6, Proto::Udp, &user());
    // v6only by default: the IPv4 socket gets nothing.
    six.bind(&sockaddr_in6(&[0; 16], 20030, 0), &user())
        .unwrap();
    let four = udp4();
    four.send_dgram(b"v4", Some(&sockaddr_in(LO, 20030)), &user())
        .unwrap();
    assert_eq!(six.recv_dgram(10, false).unwrap_err(), Errno::EAGAIN);
    // And IPv4 can bind the same port.
    let four2 = udp4();
    four2.bind(&sockaddr_in([0; 4], 20030), &user()).unwrap();
    // With IPV6_V6ONLY off, a dual socket gets IPv4, from a mapped name.
    let dual = Socket::new(Family::Inet6, Proto::Udp, &user());
    set_int(&dual, IPPROTO_IPV6, ipv6::IPV6_V6ONLY, 0);
    dual.bind(&sockaddr_in6(&[0; 16], 20031, 0), &user())
        .unwrap();
    four.send_dgram(b"m", Some(&sockaddr_in(LO, 20031)), &user())
        .unwrap();
    let r = dual.recv_dgram(10, false).unwrap();
    assert_eq!(r.data, b"m");
    let f = r.from.unwrap();
    assert_eq!(f.family, Family::Inet6);
    assert_eq!(f.addr, v4mapped(LO));
    // ::1 to ::1.
    let a6 = Socket::new(Family::Inet6, Proto::Udp, &user());
    a6.send_dgram(b"six", Some(&sockaddr_in6(&LOOPBACK6, 20030, 0)), &user())
        .unwrap();
    let r = six.recv_dgram(10, false).unwrap();
    assert_eq!(r.data, b"six");
    assert_eq!(r.from.unwrap().addr, LOOPBACK6);
    for s in [six, four, four2, dual, a6] {
        s.close();
    }
}

fn listener(port: u16) -> Arc<Socket> {
    let l = tcp4();
    set_int(&l, SOL_SOCKET, SO_REUSEADDR, 1);
    l.bind(&sockaddr_in(LO, port), &user()).unwrap();
    l.listen(5, &user()).unwrap();
    l
}

fn connected(port: u16) -> (Arc<Socket>, Arc<Socket>, Arc<Socket>) {
    let l = listener(port);
    let c = tcp4();
    c.connect(&sockaddr_in(LO, port), &user(), false).unwrap();
    let s = l.accept().unwrap();
    (l, c, s)
}

#[test]
fn tcp_connect_refused_and_established() {
    let _g = setup();
    let c = tcp4();
    assert_eq!(
        c.connect(&sockaddr_in(LO, 20040), &user(), false),
        Err(Errno::ECONNREFUSED)
    );
    // Reset: it connects no more.
    assert_eq!(
        c.connect(&sockaddr_in(LO, 20040), &user(), false),
        Err(Errno::ECONNREFUSED)
    );
    let (l, c2, s) = connected(20041);
    assert_eq!(c2.tcp_state(), Tstate::Established);
    assert_eq!(s.tcp_state(), Tstate::Established);
    assert_eq!(s.sockname(), Sockaddr::v4(LO, 20041));
    assert_eq!(s.peername().unwrap(), c2.sockname());
    assert_eq!(c2.peername().unwrap(), Sockaddr::v4(LO, 20041));
    assert_eq!(
        c2.connect(&sockaddr_in(LO, 20041), &user(), false),
        Err(Errno::EISCONN)
    );
    assert_eq!(l.accept().unwrap_err(), Errno::EAGAIN);
    // Nonblocking: EINPROGRESS, then connected.
    let c3 = tcp4();
    assert_eq!(
        c3.connect(&sockaddr_in(LO, 20041), &user(), true),
        Err(Errno::EINPROGRESS)
    );
    assert_eq!(c3.connect_done(), Ok(()));
    let s3 = l.accept().unwrap();
    for x in [c, c2, s, c3, s3, l] {
        x.close();
    }
}

#[test]
fn tcp_sendto_connects_an_unconnected_socket() {
    let _g = setup();
    let l = listener(20055);
    let to = sockaddr_in(LO, 20055);
    let c = tcp4();
    assert_eq!(c.send_stream(b"x", false), Err(Errno::ENOTCONN));
    assert_eq!(
        l.send_stream_named(b"x", false, &to, &user()),
        Err(Errno::EINVAL)
    );
    // `tcp_implied_connect`: the SYN, then the data after the handshake.
    assert_eq!(c.send_stream_named(b"hello", false, &to, &user()), Ok(5));
    let s = l.accept().unwrap();
    assert_eq!(c.tcp_state(), Tstate::Established);
    assert_eq!(s.recv_stream(100, false, false).unwrap().data, b"hello");
    // Connected, the address named is not the peer's.
    let elsewhere = sockaddr_in(LO, 20056);
    assert_eq!(c.send_stream_named(b"!", false, &elsewhere, &user()), Ok(1));
    assert_eq!(c.peername().unwrap(), Sockaddr::v4(LO, 20055));
    // Nobody listening: the reset drops the connection, and the next send
    // finds its send side shut (`SBS_CANTSENDMORE` before `so_error`).
    let r = tcp4();
    assert_eq!(r.send_stream_named(b"y", false, &elsewhere, &user()), Ok(1));
    assert_eq!(r.send_stream(b"z", false), Err(Errno::EPIPE));
    for x in [c, s, r, l] {
        x.close();
    }
}

#[test]
fn tcp_sendfile_room_and_chains() {
    let _g = setup();
    let lowat = |so: &Arc<Socket>| {
        let v = so.getopt(SOL_SOCKET, SO_SNDLOWAT).unwrap();
        i32::from_ne_bytes([v[0], v[1], v[2], v[3]])
    };
    let u = tcp4();
    assert_eq!(u.sendfile_room(1, true), Err(Errno::ENOTCONN));
    let (l, c, s) = connected(20057);
    // `SB_AUTOLOWAT`: half the buffer once `sendfile` looks.
    let hiwat = c.snd_hiwat();
    assert_eq!(c.sendfile_room(10, true), Ok(Some(hiwat as usize)));
    assert_eq!(lowat(&c), (hiwat / 2).cast_signed());
    // A chain is queued and delivered whole.
    let chain = ::tcp::Chain::from_slice(b"pages of a file").unwrap();
    c.send_chain(chain).unwrap();
    assert_eq!(
        s.recv_stream(100, false, false).unwrap().data,
        b"pages of a file"
    );
    // A low-water mark set by hand is kept.
    set_int(&s, SOL_SOCKET, SO_SNDLOWAT, 100);
    assert_eq!(s.sendfile_room(10, true).map(|r| r.is_some()), Ok(true));
    assert_eq!(lowat(&s), 100);
    c.shutdown(SHUT_WR).unwrap();
    assert_eq!(c.sendfile_room(1, true), Err(Errno::EPIPE));
    for x in [c, s, l, u] {
        x.close();
    }
}

#[test]
fn tcp_data_half_close_and_time_wait() {
    let _g = setup();
    let (l, c, s) = connected(20050);
    assert_eq!(c.send_stream(b"hello world", false), Ok(11));
    let r = s.recv_stream(5, false, false).unwrap();
    assert_eq!(r.data, b"hello");
    assert_eq!(s.nread(), 6);
    // Half-close: the server reads the rest, then the end.
    c.shutdown(SHUT_WR).unwrap();
    assert_eq!(c.send_stream(b"x", false), Err(Errno::EPIPE));
    assert_eq!(s.recv_stream(100, false, false).unwrap().data, b" world");
    assert!(s.recv_stream(100, false, false).unwrap().data.is_empty());
    assert_eq!(s.tcp_state(), Tstate::CloseWait);
    assert_eq!(c.tcp_state(), Tstate::FinWait2);
    // The other way still works.
    assert_eq!(s.send_stream(b"back", false), Ok(4));
    assert_eq!(c.recv_stream(100, false, false).unwrap().data, b"back");
    let cport = c.sockname().port;
    s.close();
    // The active closer waits in TIME_WAIT, holding its port.
    assert_eq!(c.tcp_state(), Tstate::TimeWait);
    assert!(c.recv_stream(100, false, false).unwrap().data.is_empty());
    c.close();
    let d = tcp4();
    assert_eq!(
        d.bind(&sockaddr_in(LO, cport), &user()),
        Err(Errno::EADDRINUSE)
    );
    let e = tcp4();
    set_int(&e, SOL_SOCKET, SO_REUSEADDR, 1);
    e.bind(&sockaddr_in(LO, cport), &user()).unwrap();
    d.close();
    e.close();
    l.close();
}

/// The loopback connect benchmark's refusal: the server closes first, its
/// side waits in TIME_WAIT, the client comes again from the same port, and
/// the old connection has just ended (dropped under its lock, its PCB not
/// yet out of the tables). The SYN belongs to the listener, not to a reset.
#[test]
fn tcp_syn_after_a_connection_just_ended_reaches_the_listener() {
    let _g = setup();
    let (l, c, s) = connected(20053);
    let cport = c.sockname().port;
    s.close();
    c.close();
    assert_eq!(s.tcp_state(), Tstate::TimeWait);
    s.inner.lock().tcp.as_mut().unwrap().dropped = true;
    let e = tcp4();
    set_int(&e, SOL_SOCKET, SO_REUSEADDR, 1);
    e.bind(&sockaddr_in(LO, cport), &user()).unwrap();
    assert_eq!(e.connect(&sockaddr_in(LO, 20053), &user(), false), Ok(()));
    let a = l.accept().unwrap();
    assert_eq!(e.tcp_state(), Tstate::Established);
    for x in [e, a, l] {
        x.close();
    }
}

#[test]
fn tcp_flow_control_and_window() {
    let _g = setup();
    let (l, c, s) = connected(20060);
    let big = alloc::vec![7u8; 200_000];
    let mut sent = 0;
    loop {
        match c.send_stream(&big[sent..], false) {
            Ok(n) => sent += n,
            Err(Errno::EAGAIN) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    // The receive buffer and the send buffer, full (each at least its
    // starting size; TCP rounds them to whole segments and may grow
    // them).
    let st = crate::state::of(net::vnet0());
    let rcv = usize::try_from(::tcp::get(&st.tcp.conf.recvspace)).unwrap();
    let snd = usize::try_from(::tcp::get(&st.tcp.conf.sendspace)).unwrap();
    assert!(sent >= rcv + snd, "{sent}");
    assert_eq!(c.nwrite() + s.nread(), sent);
    assert!(c.nwrite() >= snd);
    let mut got = 0;
    while got < sent {
        let r = s.recv_stream(10_000, false, false).unwrap();
        assert!(!r.data.is_empty());
        got += r.data.len();
    }
    assert_eq!(c.nwrite(), 0);
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tcp_close_with_linger_zero_resets() {
    let _g = setup();
    let (l, c, s) = connected(20070);
    let lv = [1i32.to_ne_bytes(), 0i32.to_ne_bytes()].concat();
    c.setopt(SOL_SOCKET, SO_LINGER, &lv, &user()).unwrap();
    c.close();
    assert_eq!(
        s.recv_stream(10, false, false).unwrap_err(),
        Errno::ECONNRESET
    );
    assert_eq!(s.send_stream(b"x", false), Err(Errno::EPIPE));
    s.close();
    l.close();
}

#[test]
fn tcp_write_after_peer_close_resets() {
    let _g = setup();
    let (l, c, s) = connected(20080);
    s.close();
    // The first write goes; the RST it draws ends the connection.
    assert_eq!(c.send_stream(b"a", false), Ok(1));
    assert_eq!(c.send_stream(b"b", false), Err(Errno::EPIPE));
    assert_eq!(
        c.recv_stream(10, false, false).unwrap_err(),
        Errno::ECONNRESET
    );
    c.close();
    l.close();
}

#[test]
fn accept_filter_is_absent() {
    let _g = setup();
    // No filters are loaded: `ENOENT` on a listener, `EINVAL` otherwise
    // (`accept_filt_setopt`), and the socket's lock is free afterwards.
    let l = listener(20120);
    let filter = [0u8; 256];
    assert_eq!(
        l.setopt(SOL_SOCKET, SO_ACCEPTFILTER, &filter, &user()),
        Err(Errno::ENOENT)
    );
    assert!(l.is_listening());
    let c = tcp4();
    assert_eq!(
        c.setopt(SOL_SOCKET, SO_ACCEPTFILTER, &filter, &user()),
        Err(Errno::EINVAL)
    );
    c.close();
    l.close();
}

#[test]
fn tcp_listen_backlog_and_close_aborts_queue() {
    let _g = setup();
    let l = tcp4();
    l.bind(&sockaddr_in(LO, 20090), &user()).unwrap();
    l.listen(0, &user()).unwrap();
    // Backlog 0: one complete connection (`3 * 0 / 2`); past that,
    // `solisten_clone` refuses the handshake's last ACK and the client
    // is reset (`net.inet.tcp.syncache.rst_on_sock_fail`).
    let a = tcp4();
    a.connect(&sockaddr_in(LO, 20090), &user(), false).unwrap();
    let b = tcp4();
    assert_eq!(
        b.connect(&sockaddr_in(LO, 20090), &user(), false),
        Err(Errno::ECONNRESET)
    );
    let st = crate::state::of(net::vnet0());
    assert!(st.tcp.stats.get(::tcp::tcps::LISTENDROP) >= 1);
    // Closing the listener aborts what it queued: the client is reset.
    l.close();
    assert_eq!(
        a.recv_stream(10, false, false).unwrap_err(),
        Errno::ECONNRESET
    );
    for x in [a, b] {
        x.close();
    }
}

#[test]
fn tcp_v6_v4mapped_and_oob() {
    let _g = setup();
    let l = Socket::new(Family::Inet6, Proto::Tcp, &user());
    set_int(&l, IPPROTO_IPV6, ipv6::IPV6_V6ONLY, 0);
    l.bind(&sockaddr_in6(&[0; 16], 20100, 0), &user()).unwrap();
    l.listen(-1, &user()).unwrap();
    let c = tcp4();
    c.connect(&sockaddr_in(LO, 20100), &user(), false).unwrap();
    let s = l.accept().unwrap();
    assert_eq!(s.peername().unwrap().addr, v4mapped(LO));
    assert_eq!(s.sockname().addr, v4mapped(LO));
    // Urgent data: the byte leaves the stream, the mark before it.
    c.send_stream(b"ab", false).unwrap();
    c.send_stream(b"!", true).unwrap();
    assert!(!s.at_mark());
    assert_eq!(s.recv_stream(10, false, false).unwrap().data, b"ab");
    assert!(s.at_mark());
    assert_eq!(s.recv_stream(1, false, true).unwrap().data, b"!");
    assert_eq!(s.recv_stream(1, false, true).unwrap_err(), Errno::EINVAL);
    set_int(&s, SOL_SOCKET, SO_OOBINLINE, 1);
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn pcblist_shapes() {
    let _g = setup();
    let (l, c, s) = connected(20110);
    let all = |_| true;
    let tcp = crate::export::tcp_pcblist(0, &all);
    let gen_ = size_of::<abi::inet::Xinpgen>();
    let rec = size_of::<abi::inet::Xtcpcb>();
    assert_eq!((tcp.len() - 2 * gen_) % rec, 0);
    let n = (tcp.len() - 2 * gen_) / rec;
    assert!(n >= 3);
    let udp = crate::export::udp_pcblist(0, &all);
    assert_eq!((udp.len() - 2 * gen_) % size_of::<abi::inet::Xinpcb>(), 0);
    for x in [c, s, l] {
        x.close();
    }
    let _ = (&TCB, &UDB);
}

/// A netlink request: header, fixed part, attributes.
pub(crate) fn nlreq(
    ty: u16,
    flags: u16,
    seq: u32,
    fixed: &[u8],
    attrs: &[(u16, &[u8])],
) -> std::vec::Vec<u8> {
    let mut m = std::vec::Vec::new();
    m.extend_from_slice(&0u32.to_ne_bytes());
    m.extend_from_slice(&ty.to_ne_bytes());
    m.extend_from_slice(&(flags | crate::netlink::nlm::REQUEST).to_ne_bytes());
    m.extend_from_slice(&seq.to_ne_bytes());
    m.extend_from_slice(&0u32.to_ne_bytes());
    m.extend_from_slice(fixed);
    for (t, d) in attrs {
        let len = u16::try_from(4 + d.len()).unwrap();
        m.extend_from_slice(&len.to_ne_bytes());
        m.extend_from_slice(&t.to_ne_bytes());
        m.extend_from_slice(d);
        m.resize(m.len().div_ceil(4) * 4, 0);
    }
    let len = u32::try_from(m.len()).unwrap();
    m[0..4].copy_from_slice(&len.to_ne_bytes());
    m
}

/// The (type, flags, error-or-0) of each reply message.
pub(crate) fn nlreplies(b: &[u8]) -> std::vec::Vec<(u16, u16, i32)> {
    let mut out = std::vec::Vec::new();
    let mut at = 0;
    while at + 16 <= b.len() {
        let len = u32::from_ne_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        let ty = u16::from_ne_bytes(b[at + 4..at + 6].try_into().unwrap());
        let fl = u16::from_ne_bytes(b[at + 6..at + 8].try_into().unwrap());
        let e = if ty == crate::netlink::ty::ERROR || ty == crate::netlink::ty::DONE {
            i32::from_ne_bytes(b[at + 16..at + 20].try_into().unwrap())
        } else {
            0
        };
        out.push((ty, fl, e));
        at += len.div_ceil(4) * 4;
    }
    out
}

#[test]
fn netlink_links_addresses_and_routes() {
    use crate::netlink::{Ctx, nlm, ty};
    // The requests go to the system VNET, whose tables `net()` is.
    fn handle(
        ctx: &Ctx,
        _net: &net::announce::NetLock,
        packet: &[u8],
        now_s: u64,
    ) -> alloc::vec::Vec<u8> {
        nl_handle(ctx, net::vnet0(), packet, now_s)
    }
    let _g = setup();
    let ctx = Ctx {
        port: 99,
        ext_ack: true,
        may_addaddr: true,
        may_deladdr: true,
        may_route: true,
        ..Ctx::default()
    };
    // ifconfig's link dump: lo0, then the end (no separate ack).
    let r = handle(
        &ctx,
        net(),
        &nlreq(ty::GETLINK, nlm::DUMP | nlm::ACK, 1, &[0; 16], &[]),
        0,
    );
    let kinds = nlreplies(&r);
    assert_eq!(kinds.first().map(|k| k.0), Some(ty::NEWLINK));
    assert_eq!(
        kinds.last(),
        Some(&(
            ty::DONE,
            nlm::DUMP | nlm::ACK | nlm::REQUEST | nlm::MULTI,
            0
        ))
    );
    assert!(r.windows(4).any(|w| w == b"lo0\0"));
    // One link by name, acknowledged.
    let r = handle(
        &ctx,
        net(),
        &nlreq(
            ty::GETLINK,
            nlm::ACK,
            2,
            &[0; 16],
            &[(abi::netlink::IFLA_IFNAME, b"lo0\0")],
        ),
        0,
    );
    assert_eq!(
        nlreplies(&r),
        [
            (ty::NEWLINK, nlm::ACK | nlm::REQUEST, 0),
            (ty::ERROR, nlm::CAPPED, 0)
        ]
    );
    let r = handle(
        &ctx,
        net(),
        &nlreq(
            ty::GETLINK,
            nlm::ACK,
            3,
            &[0; 16],
            &[(abi::netlink::IFLA_IFNAME, b"em0\0")],
        ),
        0,
    );
    assert_eq!(nlreplies(&r), [(ty::ERROR, 0, Errno::ENODEV.get())]);
    // The IPv4 addresses of lo0.
    let mut ifa = [0u8; 8];
    ifa[0] = abi::inet::AF_INET;
    ifa[4..8].copy_from_slice(&1u32.to_ne_bytes());
    let r = handle(&ctx, net(), &nlreq(ty::GETADDR, nlm::DUMP, 4, &ifa, &[]), 0);
    assert_eq!(
        nlreplies(&r).iter().filter(|k| k.0 == ty::NEWADDR).count(),
        1
    );
    assert_eq!(r[17], 8, "prefix length");
    // ifconfig lo0 inet 127.0.0.2/32 alias, then -alias.
    let mut ifa2 = ifa;
    ifa2[1] = 32;
    let add = nlreq(
        ty::NEWADDR,
        nlm::ACK,
        5,
        &ifa2,
        &[(abi::netlink::IFA_LOCAL, &[127, 0, 0, 2])],
    );
    assert_eq!(
        nlreplies(&handle(&ctx, net(), &add, 0)),
        [(ty::ERROR, nlm::CAPPED, 0)]
    );
    assert!(
        net()
            .lock()
            .is_local(Family::Inet, &addr::from_v4([127, 0, 0, 2]), 0)
    );
    let del = nlreq(
        ty::DELADDR,
        nlm::ACK,
        6,
        &ifa2,
        &[(abi::netlink::IFA_LOCAL, &[127, 0, 0, 2])],
    );
    assert_eq!(
        nlreplies(&handle(&ctx, net(), &del, 0)),
        [(ty::ERROR, nlm::CAPPED, 0)]
    );
    assert!(
        !net()
            .lock()
            .is_local(Family::Inet, &addr::from_v4([127, 0, 0, 2]), 0)
    );
    // Without the privilege.
    let user = Ctx {
        port: 98,
        ..Ctx::default()
    };
    assert_eq!(
        nlreplies(&handle(&user, net(), &add, 0))[0].2,
        Errno::EPERM.get()
    );
    // route add -inet6 ::ffff:0.0.0.0 -prefixlen 96 ::1 -reject: once.
    let mut rtm = [0u8; 12];
    rtm[0] = abi::inet::AF_INET6;
    rtm[1] = 96;
    rtm[7] = abi::netlink::RTN_PROHIBIT;
    let dst = v4mapped([0; 4]);
    let one = LOOPBACK6;
    let route = nlreq(
        ty::NEWROUTE,
        nlm::ACK | nlm::CREATE,
        7,
        &rtm,
        &[
            (abi::netlink::NL_RTA_DST, &dst),
            (abi::netlink::NL_RTA_GATEWAY, &one),
        ],
    );
    assert_eq!(
        nlreplies(&handle(&ctx, net(), &route, 0)),
        [(ty::ERROR, nlm::CAPPED, 0)]
    );
    assert_eq!(
        nlreplies(&handle(&ctx, net(), &route, 0))[0].2,
        Errno::EEXIST.get()
    );
    assert_eq!(
        net().lock().lookup(Family::Inet6, &v4mapped([10, 0, 0, 1])),
        Err(crate::ifnet::NoRoute::Rejected)
    );
    // route get 127.0.0.1.
    let mut get = [0u8; 12];
    get[0] = abi::inet::AF_INET;
    let r = handle(
        &ctx,
        net(),
        &nlreq(
            ty::GETROUTE,
            0,
            8,
            &get,
            &[(abi::netlink::NL_RTA_DST, &[127, 0, 0, 1])],
        ),
        0,
    );
    assert_eq!(nlreplies(&r)[0].0, ty::NEWROUTE);
    // An unknown type.
    assert_eq!(
        nlreplies(&handle(&ctx, net(), &nlreq(99, 0, 9, &[], &[]), 0))[0].2,
        Errno::EOPNOTSUPP.get()
    );
    let mut del = rtm;
    del[7] = 0;
    let unroute = nlreq(
        ty::DELROUTE,
        nlm::ACK,
        10,
        &del,
        &[(abi::netlink::NL_RTA_DST, &dst)],
    );
    assert_eq!(
        nlreplies(&handle(&ctx, net(), &unroute, 0)),
        [(ty::ERROR, nlm::CAPPED, 0)]
    );
}

#[test]
fn iflist_records() {
    let _g = setup();
    let n = net().lock();
    let b = crate::rtmsg::iflist(&n, 0, 0, true, &|_| true);
    drop(n);
    // Each record: its length (aligned), version 5, a type.
    let mut at = 0;
    let mut types = std::vec::Vec::new();
    while at < b.len() {
        let len = usize::from(u16::from_ne_bytes([b[at], b[at + 1]]));
        assert_eq!(len % 8, 0);
        assert_eq!(b[at + 2], abi::net::RTM_VERSION);
        types.push(b[at + 3]);
        at += len;
    }
    assert_eq!(at, b.len());
    assert_eq!(types[0], abi::net::rtm::IFINFO);
    assert!(types[1..].iter().all(|&t| t == abi::net::rtm::NEWADDR));
    assert_eq!(types.len(), 4, "the link and three addresses");
    // The routing table: the host route to 127.0.0.1 among them.
    let n = net().lock();
    let d = crate::rtmsg::dump(&n, abi::inet::AF_INET, Some(0), 0);
    assert!(!d.is_empty());
    assert_eq!(d[3], abi::net::rtm::GET);
}

/// Runs the splice worker until nothing waits (at most `turns` turns);
/// returns whether work was still queued after them.
fn splice_drain(turns: usize) -> bool {
    for _ in 0..turns {
        // Time for delayed acknowledgements (and the small sends Nagle
        // holds for them) to go.
        crate::advance(50_000_000);
        if crate::splice::pending() {
            crate::splice::run();
        } else {
            return false;
        }
    }
    crate::splice::pending()
}

/// Two connections, `left` and `right`, with `left.1` spliced both ways
/// with `right.0`, as `socket_splice.c`'s `splice_conn_init` makes them.
fn splice_conn(port: u16, max: i64) -> [Arc<Socket>; 6] {
    let (l1, a0, a1) = connected(port);
    let (l2, b1, b0) = connected(port + 1);
    // `connected` gives (listener, client, accepted): left[0] writes,
    // left[1] is the accepted end; right[0] the accepted, right[1] the
    // client.
    a1.splice(&b0, max).unwrap();
    b0.splice(&a1, max).unwrap();
    l1.close();
    l2.close();
    [a0, a1, b0, b1, l1, l2]
}

#[test]
fn splice_moves_both_ways_and_counts() {
    let _g = setup();
    let [a0, a1, b0, b1, ..] = splice_conn(20300, 0);
    assert_eq!(a1.splice_sent(), 0);
    assert_eq!(a0.send_stream(b"M", false), Ok(1));
    assert!(!splice_drain(10));
    assert_eq!(b1.recv_stream(10, false, false).unwrap().data, b"M");
    assert_eq!(a1.splice_sent(), 1);
    assert_eq!(b0.splice_sent(), 0);
    assert_eq!(a1.nread(), 0);
    assert_eq!(b1.send_stream(b"J", false), Ok(1));
    assert!(!splice_drain(10));
    assert_eq!(a0.recv_stream(10, false, false).unwrap().data, b"J");
    assert_eq!(b0.splice_sent(), 1);
    // A spliced source is not readable.
    assert_eq!(a0.send_stream(b"x", false), Ok(1));
    assert_eq!(a1.poll(abi::event::POLLIN, None), 0);
    assert!(!splice_drain(10));
    assert_eq!(b1.recv_stream(10, false, false).unwrap().data, b"x");
    // Unsplicing keeps the counts; a second time is ENOTCONN.
    a1.unsplice().unwrap();
    b0.unsplice().unwrap();
    assert_eq!(a1.unsplice(), Err(Errno::ENOTCONN));
    assert_eq!(a1.splice_sent(), 2);
    assert_eq!(b0.splice_sent(), 1);
    // Unspliced, the data stays.
    assert_eq!(a0.send_stream(b"y", false), Ok(1));
    assert!(!splice_drain(10));
    assert_eq!(a1.recv_stream(10, false, false).unwrap().data, b"y");
    // Splicing again counts anew.
    a1.splice(&b0, 0).unwrap();
    assert_eq!(a1.splice_sent(), 0);
    a1.unsplice().unwrap();
    for x in [a0, a1, b0, b1] {
        x.close();
    }
}

#[test]
fn splice_refusals() {
    let _g = setup();
    let (l1, a0, a1) = connected(20310);
    let (l2, b1, b0) = connected(20311);
    assert_eq!(a1.splice(&b0, -3).unwrap_err(), Errno::EINVAL);
    assert_eq!(a1.unsplice(), Err(Errno::ENOTCONN));
    a1.splice(&b0, 0).unwrap();
    // A spliced source, and a sink spliced to.
    assert_eq!(a1.splice(&b1, 0).unwrap_err(), Errno::EBUSY);
    assert_eq!(a0.splice(&b0, 0).unwrap_err(), Errno::EBUSY);
    // The refused splice of `a0` left it unspliced.
    assert_eq!(a0.unsplice(), Err(Errno::ENOTCONN));
    a1.unsplice().unwrap();
    // Unconnected, listening, UDP.
    let u = tcp4();
    assert_eq!(a1.splice(&u, 0).unwrap_err(), Errno::ENOTCONN);
    assert_eq!(u.splice(&b0, 0).unwrap_err(), Errno::ENOTCONN);
    assert_eq!(a1.splice(&l1, 0).unwrap_err(), Errno::EINVAL);
    assert_eq!(l1.splice(&a1, 0).unwrap_err(), Errno::EINVAL);
    assert_eq!(l1.unsplice(), Err(Errno::EINVAL));
    assert_eq!(l1.splice_sent(), 0);
    let d = udp4();
    assert_eq!(a1.splice(&d, 0).unwrap_err(), Errno::EPROTONOSUPPORT);
    // Nothing was left spliced.
    assert_eq!(a1.unsplice(), Err(Errno::ENOTCONN));
    for x in [a0, a1, b0, b1, l1, l2, u, d] {
        x.close();
    }
}

#[test]
fn splice_limit_unsplices() {
    let _g = setup();
    let [a0, a1, b0, b1, ..] = splice_conn(20320, 129);
    let buf = [b'A'; 128];
    assert_eq!(a0.send_stream(&buf, false), Ok(128));
    assert!(!splice_drain(10));
    assert_eq!(b1.recv_stream(1000, false, false).unwrap().data.len(), 128);
    assert_eq!(a1.splice_sent(), 128);
    // Two bytes: the limit takes one, and the other stays.
    assert_eq!(a0.send_stream(b"BC", false), Ok(2));
    assert!(!splice_drain(10));
    assert_eq!(b1.recv_stream(10, false, false).unwrap().data, b"B");
    assert_eq!(a1.splice_sent(), 129);
    assert!(!a1.is_spliced());
    assert_eq!(a1.recv_stream(10, false, false).unwrap().data, b"C");
    assert!(b0.is_spliced());
    for x in [a0, a1, b0, b1] {
        x.close();
    }
}

#[test]
fn splice_ends_with_the_connection() {
    let _g = setup();
    let [a0, a1, b0, b1, ..] = splice_conn(20330, 0);
    // The source's peer closes: the next transfer finds the end.
    a0.close();
    assert!(!splice_drain(10));
    assert!(!a1.is_spliced());
    assert!(b0.is_spliced());
    // A closed sink ends the splice to it.
    b0.close();
    assert!(!b0.is_spliced());
    assert_eq!(b0.unsplice(), Err(Errno::ENOTCONN));
    for x in [a1, b1] {
        x.close();
    }
}

#[test]
fn splice_flow_control_and_loop() {
    let _g = setup();
    let [a0, a1, b0, b1, ..] = splice_conn(20340, 0);
    // More than all the buffers hold, moved as the reader reads.
    let big = alloc::vec![7u8; 1_000_000];
    let (mut sent, mut got) = (0, 0);
    while got < big.len() {
        if sent < big.len() {
            match a0.send_stream(&big[sent..], false) {
                Ok(n) => sent += n,
                Err(Errno::EAGAIN) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        splice_drain(100);
        match b1.recv_stream(100_000, false, false) {
            Ok(r) => got += r.data.len(),
            Err(Errno::EAGAIN) => {}
            Err(e) => panic!("{e:?}"),
        }
    }
    assert_eq!(got, big.len());
    assert_eq!(a1.splice_sent(), 1_000_000);
    for x in [a0, a1, b0, b1] {
        x.close();
    }
    // A connection spliced to itself loops until it closes.
    let (l, c, s) = connected(20345);
    c.splice(&s, 0).unwrap();
    s.splice(&c, 0).unwrap();
    assert_eq!(c.send_stream(b"*", false), Ok(1));
    assert!(splice_drain(50));
    c.close();
    s.close();
    assert!(!splice_drain(10));
    l.close();
}

#[test]
fn tcp6_connect_to_the_unspecified_address_is_loopback() {
    let _g = setup();
    let l = Socket::new(Family::Inet6, Proto::Tcp, &root());
    l.bind(&sockaddr_in6(&[0; 16], 0, 0), &root()).unwrap();
    l.listen(1, &root()).unwrap();
    let port = l.sockname().port;
    let c = Socket::new(Family::Inet6, Proto::Tcp, &root());
    c.connect(&sockaddr_in6(&[0; 16], port, 0), &root(), true)
        .or_else(|e| {
            if e == Errno::EINPROGRESS {
                Ok(())
            } else {
                Err(e)
            }
        })
        .unwrap();
    c.close();
    l.close();
}

#[test]
fn tcp4_connect_to_a_wildcard_listener() {
    let _g = setup();
    let l = Socket::new(Family::Inet, Proto::Tcp, &root());
    l.bind(&sockaddr_in([0; 4], 0), &root()).unwrap();
    l.listen(1, &root()).unwrap();
    let port = l.sockname().port;
    let c = Socket::new(Family::Inet, Proto::Tcp, &root());
    c.connect(&sockaddr_in(LO, port), &root(), true)
        .or_else(|e| {
            if e == Errno::EINPROGRESS {
                Ok(())
            } else {
                Err(e)
            }
        })
        .unwrap();
    c.close();
    l.close();
}

/// `sys/net/if_clone_test:lo_ipv6_up_stress`: a cloned loopback's
/// `fe80::1` is its own, so destroying it leaves `lo0`'s routes (and
/// `::1`, which only the first loopback gets) alone.
#[test]
fn a_cloned_loopback_leaves_lo0_alone() {
    let _g = setup();
    let v = net::vnet0();
    let ctx = net::clone::Ctx {
        now: 0,
        hostuuid: "6b0c3f6e-1111-2222-3333-444455556666".into(),
        jail: "0".into(),
        random: [7; 12],
    };
    let mut ll = [0u8; 16];
    ll[0] = 0xfe;
    ll[1] = 0x80;
    ll[15] = 1;
    let up = |name: &[u8]| {
        let mut n = v.net.lock();
        let i = n.by_name(name).unwrap().index;
        n.with_iface(name, |i| i.nd6_flags &= !abi::net::nd6_iff::IFDISABLED);
        let flags = n.by_index(i).unwrap().flags | abi::net::iff::UP;
        n.set_flags(name, flags).unwrap();
        n.in6_if_up(i);
        i
    };
    let lo0 = up(b"lo0");
    let host_routes = |v: &net::Vnet| {
        let mut r: alloc::vec::Vec<In6> = v
            .net
            .lock()
            .routes
            .iter()
            .filter(|r| {
                r.family == Family::Inet6
                    && r.plen == 128
                    && matches!(r.gateway, net::ifnet::Gateway::Link(i) if i == lo0)
            })
            .map(|r| r.dst)
            .collect();
        r.sort_unstable();
        r
    };
    let before = host_routes(v);
    assert!(before.contains(&LOOPBACK6) && before.contains(&ll));
    let name = net::clone::create(v, b"lo", &ctx).unwrap();
    let i = up(name.as_bytes());
    assert!(
        !v.net
            .lock()
            .by_index(i)
            .unwrap()
            .addrs
            .iter()
            .any(|a| a.family == Family::Inet6 && a.addr == LOOPBACK6)
    );
    net::clone::destroy(v, name.as_bytes()).unwrap();
    assert_eq!(host_routes(v), before);
    let s = Socket::new(Family::Inet6, Proto::Udp, &user());
    s.bind(&sockaddr_in6(&LOOPBACK6, 20090, 0), &user())
        .unwrap();
    s.send_dgram(b"x", Some(&sockaddr_in6(&LOOPBACK6, 20090, 0)), &user())
        .unwrap();
    assert_eq!(s.recv_dgram(10, false).unwrap().data, b"x");
    s.close();
}

/// A TLS 1.2 AES-GCM session's parameters, sequence number 5.
fn tls_en() -> ::ktls::Enable<'static> {
    ::ktls::Enable {
        cipher_key: &[0x11; 16],
        iv: &[0x22; 4],
        auth_key: &[],
        cipher_algorithm: abi::ktls::CRYPTO_AES_NIST_GCM_16,
        auth_algorithm: 0,
        flags: 0,
        vmajor: abi::ktls::TLS_MAJOR_VER_ONE,
        vminor: abi::ktls::TLS_MINOR_VER_TWO,
        rec_seq: 5u64.to_be_bytes(),
    }
}

/// What a `ktls` thread would do.
fn tls_run() {
    while let Some(so) = crate::tls::next() {
        so.ktls_decrypt();
    }
}

/// Everything `s` has received.
fn drain(s: &Arc<Socket>) -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::new();
    while let Ok(r) = s.recv_stream(1 << 20, false, false) {
        if r.data.is_empty() {
            break;
        }
        v.extend_from_slice(&r.data);
    }
    v
}

/// A record of `data` as a peer would send it.
fn tls_record(tx: &mut ::ktls::Tx, rtype: u8, data: &[u8]) -> alloc::vec::Vec<u8> {
    let l = tx.layout();
    let mut rec = alloc::vec![0; l.record_len(data.len())];
    rec[l.hlen..l.hlen + data.len()].copy_from_slice(data);
    tx.seal(rtype, &mut rec, data.len(), &mut |_| {});
    rec
}

#[test]
fn tls_send_seals_records_in_order() {
    let _g = setup();
    let (l, c, s) = connected(20071);
    c.tls_enable_tx(&tls_en()).unwrap();
    assert_eq!(c.tls_enable_tx(&tls_en()), Err(Errno::EALREADY));
    // More than a record: 16384 and then the rest, in two records.
    let data: alloc::vec::Vec<u8> = (0..20000).map(|i| u8::try_from(i % 253).unwrap()).collect();
    assert_eq!(c.send_stream(&data, false), Ok(data.len()));
    let wire = drain(&s);
    let rx = ::ktls::Session::new(&tls_en(), ::ktls::Direction::Rx).unwrap();
    let hlen = rx.layout().hlen;
    let (mut at, mut seq, mut got) = (0, 5, alloc::vec::Vec::new());
    while at < wire.len() {
        let len = rx.check_header(&wire[at..at + hlen]).unwrap();
        let mut rec = wire[at..at + len].to_vec();
        let o = rx.open(&mut rec, seq).unwrap();
        assert_eq!(o.rtype, abi::ktls::TLS_RLTYPE_APP);
        got.extend_from_slice(&rec[o.start..o.start + o.len]);
        at += len;
        seq += 1;
    }
    assert_eq!(seq, 7);
    assert_eq!(got, data);
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tls_send_of_a_chain_is_sealed_too() {
    let _g = setup();
    let (l, c, s) = connected(20072);
    c.tls_enable_tx(&tls_en()).unwrap();
    let chain = ::tcp::Chain::from_slice(b"pages of a file").unwrap();
    c.send_chain(chain).unwrap();
    let mut wire = drain(&s);
    let rx = ::ktls::Session::new(&tls_en(), ::ktls::Direction::Rx).unwrap();
    let o = rx.open(&mut wire, 5).unwrap();
    assert_eq!(&wire[o.start..o.start + o.len], b"pages of a file");
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tls_receive_reads_record_by_record() {
    use abi::ktls::{TLS_RLTYPE_ALERT, TLS_RLTYPE_APP};
    use abi::socket::MSG_EOR;
    let _g = setup();
    let (l, c, s) = connected(20073);
    set_int(&c, abi::inet::IPPROTO_TCP, abi::inet::tcp::TCP_NODELAY, 1);
    s.tls_enable_rx(&tls_en()).unwrap();
    let mut tx = ::ktls::Tx::new(&tls_en(), &mut |_| {}).unwrap();
    let one = tls_record(&mut tx, TLS_RLTYPE_APP, b"first");
    let two = tls_record(&mut tx, TLS_RLTYPE_ALERT, b"second");
    // Half a record is nothing yet, and TCP counts it as held.
    assert_eq!(c.send_stream(&one[..7], false), Ok(7));
    tls_run();
    assert_eq!(s.nread(), 0);
    assert_eq!(s.recv_stream(100, false, false).unwrap_err(), Errno::EAGAIN);
    assert_eq!(c.send_stream(&one[7..], false), Ok(one.len() - 7));
    assert_eq!(c.send_stream(&two, false), Ok(two.len()));
    tls_run();
    assert_eq!(s.nread(), 11);
    // One read stops at a record's end, the first read of it with its
    // control message, and a short read does not end it.
    let r = s.recv_stream(2, false, false).unwrap();
    assert_eq!(r.data, b"fi");
    assert_eq!(r.flags & MSG_EOR, 0);
    assert_eq!(r.tls, Some([TLS_RLTYPE_APP, 3, 3, 0, 0, 5]));
    let r = s.recv_stream(100, false, false).unwrap();
    assert_eq!(r.data, b"rst");
    assert_eq!(r.flags & MSG_EOR, MSG_EOR);
    assert_eq!(r.tls, None);
    // `MSG_TLSAPPDATA` stops before an alert, and leaves it.
    assert_eq!(s.recv_tls_app(100, false).unwrap_err(), Errno::ENXIO);
    let r = s.recv_stream(100, true, false).unwrap();
    assert_eq!(r.data, b"second");
    let r = s.recv_stream(100, false, false).unwrap();
    assert_eq!(r.tls, Some([TLS_RLTYPE_ALERT, 3, 3, 0, 0, 6]));
    assert_eq!(r.data, b"second");
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tls_receive_takes_what_was_there_for_records() {
    let _g = setup();
    let (l, c, s) = connected(20074);
    let mut tx = ::ktls::Tx::new(&tls_en(), &mut |_| {}).unwrap();
    let rec = tls_record(&mut tx, abi::ktls::TLS_RLTYPE_APP, b"early");
    assert_eq!(c.send_stream(&rec, false), Ok(rec.len()));
    assert_eq!(s.nread(), rec.len());
    s.tls_enable_rx(&tls_en()).unwrap();
    assert_eq!(s.nread(), 0);
    tls_run();
    assert_eq!(s.recv_stream(100, false, false).unwrap().data, b"early");
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tls_receive_loses_a_bad_record_and_goes_on() {
    let _g = setup();
    let (l, c, s) = connected(20075);
    set_int(&c, abi::inet::IPPROTO_TCP, abi::inet::tcp::TCP_NODELAY, 1);
    s.tls_enable_rx(&tls_en()).unwrap();
    let mut tx = ::ktls::Tx::new(&tls_en(), &mut |_| {}).unwrap();
    let mut bad = tls_record(&mut tx, abi::ktls::TLS_RLTYPE_APP, b"spoilt");
    let at = bad.len() - 1;
    bad[at] ^= 1;
    let good = tls_record(&mut tx, abi::ktls::TLS_RLTYPE_APP, b"fine");
    assert_eq!(c.send_stream(&bad, false), Ok(bad.len()));
    assert_eq!(c.send_stream(&good, false), Ok(good.len()));
    tls_run();
    // What was opened comes first, then the error, once.
    assert_eq!(s.recv_stream(100, false, false).unwrap().data, b"fine");
    let e = s.recv_stream(100, false, false).unwrap_err();
    assert_eq!(e, Errno::EBADMSG);
    assert_eq!(s.recv_stream(100, false, false).unwrap_err(), Errno::EAGAIN);
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tls_receive_drops_the_connection_when_out_of_step() {
    let _g = setup();
    let (l, c, s) = connected(20076);
    set_int(&c, abi::inet::IPPROTO_TCP, abi::inet::tcp::TCP_NODELAY, 1);
    s.tls_enable_rx(&tls_en()).unwrap();
    assert_eq!(c.send_stream(&[0x17, 9, 9, 0, 40], false), Ok(5));
    assert_eq!(c.send_stream(&[0; 40], false), Ok(40));
    tls_run();
    assert_eq!(s.recv_stream(100, false, false).unwrap_err(), Errno::EINVAL);
    // The peer got a reset.
    assert_eq!(
        c.recv_stream(100, false, false).unwrap_err(),
        Errno::ECONNRESET
    );
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tls_a_stream_ending_inside_a_record_is_an_error() {
    let _g = setup();
    let (l, c, s) = connected(20077);
    s.tls_enable_rx(&tls_en()).unwrap();
    assert_eq!(c.send_stream(&[0x17, 3, 3, 0, 40, 1, 2], false), Ok(7));
    c.shutdown(SHUT_WR).unwrap();
    tls_run();
    let e = s.recv_stream(100, false, false).unwrap_err();
    assert_eq!(e, Errno::EMSGSIZE);
    for x in [c, s, l] {
        x.close();
    }
}

#[test]
fn tls_refusals() {
    let _g = setup();
    // `solisten_proto_check`, and a listening socket's I/O lock.
    let t = tcp4();
    t.tls_enable_tx(&tls_en()).unwrap();
    assert_eq!(t.listen(1, &user()), Err(Errno::EINVAL));
    t.close();
    let lis = listener(20078);
    assert_eq!(lis.tls_enable_tx(&tls_en()), Err(Errno::ENOTCONN));
    assert_eq!(lis.tls_enable_rx(&tls_en()), Err(Errno::ENOTCONN));
    lis.close();
    // Only a suite TLS 1.0 can send.
    let (l, c, s) = connected(20079);
    assert_eq!(s.send_tls(b"x", 23, false, false, None), Err(Errno::EINVAL));
    c.tls_enable_tx(&tls_en()).unwrap();
    assert_eq!(c.send_tls(&[], 23, false, false, None), Err(Errno::EINVAL));
    for x in [c, s, l] {
        x.close();
    }
}
