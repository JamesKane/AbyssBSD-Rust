// SPDX-License-Identifier: BSD-2-Clause
//! Protocol control blocks: each socket's addresses and ports, and the
//! rules that decide what may bind or connect where and which socket a
//! datagram or connection reaches, as FreeBSD's `in_pcb.c` and
//! `in6_pcb.c` decide them.
//!
//! A table holds every PCB of one protocol, by id. A PCB is "hashed"
//! (`INP_INHASHLIST`) once it has a port; lookups see hashed ones only.
//! Unconnected hashed PCBs are FreeBSD's wildcard hash, connected ones
//! its exact hash.
//!
//! Behavior reference: sys/netinet/in_pcb.c (`in_pcbbind_avail`,
//! `in_pcbbind_setup`, `in_pcb_lport_dest`, `in_pcbconnect`,
//! `in_pcbdisconnect`, `in_pcblookup_local`, `in_pcblookup_hash_locked`),
//! sys/netinet6/in6_pcb.c (the same for IPv6, `in6_pcbsetport`).

use alloc::boxed::Box;
#[cfg(test)]
use alloc::collections::BTreeSet;
use alloc::sync::{Arc, Weak};
use core::ops::{Deref, DerefMut};

use abi::errno::Errno;
use abi::inet::{INP_IPV4, INP_IPV6, INP_IPV6PROTO, inp};
use abi::socket::{SO_REUSEADDR, SO_REUSEPORT, SO_REUSEPORT_LB};
use sync::SpinLock;

use crate::addr::{
    ANY, In6, LOOPBACK6, Sockaddr, from_v4, is_broadcast4, is_multicast4, is_multicast6,
    is_unspecified, is_v4mapped, v4_of,
};
use crate::jailnet::{Af, JailNet};
use crate::{Cred, Family, Proto, Socket, tune};

/// One PCB (`struct inpcb`).
#[derive(Debug)]
pub struct Pcb {
    pub(crate) so: Weak<Socket>,
    /// Its socket's VNET, whose addresses and routes it binds and
    /// connects by.
    pub vnet: Arc<net::Vnet>,
    /// The socket's domain.
    pub family: Family,
    /// `inp_vflag`.
    pub vflag: u8,
    /// `inp_flags`, `inp_flags2`.
    pub flags: i32,
    pub flags2: i32,
    /// PCB form: IPv4 in the last four bytes.
    pub laddr: In6,
    pub faddr: In6,
    pub lport: u16,
    pub fport: u16,
    /// The zone of a link-local address (`ie6_zoneid`).
    pub zone: u32,
    /// `INP_INHASHLIST`.
    pub hashed: bool,
    /// The creator's uid (`inp_cred->cr_uid`).
    pub uid: u32,
    /// The creator's jail's address policy (`inp_cred->cr_prison`); `None` out of any jail.
    pub jail: Option<Arc<JailNet>>,
    /// `inp_gencnt`.
    pub gencnt: u64,
    /// A TCP connection in `TIME_WAIT` after its socket went: when it
    /// ends (the table's clock).
    pub tw_until: Option<u64>,
    /// A raw socket's protocol (`inp_ip_p`).
    pub ip_p: u8,
    /// The flow label of `inp_flow`, which a connected IPv6 socket's
    /// datagrams carry.
    pub flow: u32,
    /// Where the table's lookup indices hold it, as of the last change.
    idx: Option<Indexed>,
    /// Its entry in the table's connected hash for the packet paths, as
    /// last published.
    conn: Option<crate::pcbhash::Conn>,
}

/// A jailed socket's source: the jail's primary address when it may not choose, or when the
/// route's choice is not one of its addresses (`in_pcbladdr`, `in6_selectsrc`).
pub(crate) fn jail_source(jail: &Option<Arc<JailNet>>, af: Af, chosen: In6) -> Result<In6, Errno> {
    let Some(j) = jail else {
        return Ok(chosen);
    };
    if let Some(f) = j.forced_source(af) {
        return Ok(f);
    }
    if j.allows(af, &chosen) {
        return Ok(chosen);
    }
    match j.primary(af)? {
        Some(p) => Ok(p),
        None => Err(Errno::EADDRNOTAVAIL),
    }
}

/// `prison_equal_ipN`: whether two creators' jails share one address policy (always, out of
/// any jail).
fn same_jail(a: &Option<Arc<JailNet>>, b: &Option<Arc<JailNet>>, af: Af) -> bool {
    (a.is_none() && b.is_none()) || JailNet::equal(a, b, af)
}

/// A hashed PCB's place in the lookup indices: its VNET, ports, and
/// whether it is connected (in the exact index too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Indexed {
    vnet: u32,
    lport: u16,
    fport: u16,
    connected: bool,
}

impl Pcb {
    fn v4(&self) -> bool {
        self.vflag & INP_IPV4 != 0
    }

    fn v6(&self) -> bool {
        self.vflag & INP_IPV6 != 0
    }

    fn laddr4(&self) -> [u8; 4] {
        v4_of(&self.laddr)
    }

    fn faddr4(&self) -> [u8; 4] {
        v4_of(&self.faddr)
    }

    /// Unconnected (`inp_faddr` the wildcard).
    fn wild(&self) -> bool {
        is_unspecified(&self.faddr)
    }

    /// The socket, if it is still there.
    #[must_use]
    pub fn socket(&self) -> Option<Arc<Socket>> {
        self.so.upgrade()
    }
}

/// A protocol's PCBs (`struct inpcbinfo`).
#[derive(Debug)]
pub struct Table {
    /// By id; boxed, so the map's moves are of pointers, not PCBs.
    pcbs: intmap::IntMap<u64, Box<Pcb>>,
    /// The ids in PCB order (`ipi_listhead`, oldest first), including
    /// `dead` ones of PCBs since freed, dropped lazily.
    order: alloc::collections::VecDeque<u64>,
    dead: usize,
    /// Hashed PCBs by VNET and local port (`ipi_porthashbase`, and the
    /// wildcard hash's role): every lookup that names a local port
    /// looks only here, in PCB order.
    ports: Index,
    /// Hashed connected PCBs by VNET and both ports (`ipi_hashbase`,
    /// the exact four-tuple hash).
    exact: Index,
    /// Hashed unconnected PCBs by VNET and local port (`ipi_hash_wild`):
    /// where a segment no connection takes finds its listener, however
    /// many connections share the port.
    wild: Index,
    /// `ipi_gencnt`.
    pub gencnt: u64,
    /// `ipi_lastport`, `ipi_lasthi`, `ipi_lastlow`.
    last: [u16; 3],
    /// The earliest `TIME_WAIT` end, to reap lazily.
    next_reap: u64,
    /// The connected PCBs for lookups without the lock, if this table's
    /// packet paths use them.
    hash: Option<&'static crate::pcbhash::Exact>,
}

impl Table {
    const fn new(hash: Option<&'static crate::pcbhash::Exact>) -> Self {
        Self {
            hash,
            pcbs: intmap::IntMap::new(),
            order: alloc::collections::VecDeque::new(),
            dead: 0,
            ports: Index::new(),
            exact: Index::new(),
            wild: Index::new(),
            gencnt: 0,
            last: [0; 3],
            next_reap: u64::MAX,
        }
    }
}

/// A lookup index (one of `inpcbinfo`'s hashes): the PCB ids under each
/// key, in PCB order. A key is a VNET and a port or two, packed
/// ([`port_key`], [`ports_key`]).
#[derive(Debug)]
struct Index(intmap::IntMap<u64, Ids>);

/// The PCBs under one key: most keys have one (a connection's ports).
#[derive(Debug)]
enum Ids {
    One(u64),
    /// Two or more, sorted.
    Many(alloc::collections::VecDeque<u64>),
}

const fn port_key(vnet: u32, lport: u16) -> u64 {
    (vnet as u64) << 32 | lport as u64
}

const fn ports_key(vnet: u32, lport: u16, fport: u16) -> u64 {
    (vnet as u64) << 32 | (lport as u64) << 16 | fport as u64
}

impl Index {
    const fn new() -> Self {
        Self(intmap::IntMap::new())
    }

    fn insert(&mut self, key: u64, id: u64) {
        match self.0.get_mut(&key) {
            None => {
                self.0.insert(key, Ids::One(id));
            }
            Some(Ids::One(x)) => {
                let x = *x;
                if x != id {
                    let v = if x < id { [x, id] } else { [id, x] };
                    self.0.insert(key, Ids::Many(v.into_iter().collect()));
                }
            }
            Some(Ids::Many(v)) => {
                // New PCBs have the highest ids: usually a push.
                if v.back().is_none_or(|&b| b < id) {
                    v.push_back(id);
                } else if let Err(i) = v.binary_search(&id) {
                    v.insert(i, id);
                }
            }
        }
    }

    fn remove(&mut self, key: u64, id: u64) {
        match self.0.get_mut(&key) {
            Some(Ids::One(x)) if *x == id => {
                self.0.remove(&key);
            }
            Some(Ids::Many(v)) => {
                // The oldest usually go first (TIME_WAIT's end).
                if v.front() == Some(&id) {
                    v.pop_front();
                } else if let Ok(i) = v.binary_search(&id) {
                    v.remove(i);
                }
                if v.len() == 1 {
                    let x = v[0];
                    self.0.insert(key, Ids::One(x));
                }
            }
            _ => {}
        }
    }

    /// The ids under `key`, in PCB order.
    fn ids(&self, key: u64) -> impl Iterator<Item = u64> + '_ {
        let (one, many) = match self.0.get(&key) {
            None => (None, None),
            Some(Ids::One(x)) => (Some(*x), None),
            Some(Ids::Many(v)) => (None, Some(v.iter().copied())),
        };
        one.into_iter().chain(many.into_iter().flatten())
    }

    /// Every (key, id), for the tests' checks.
    #[cfg(test)]
    fn all(&self) -> BTreeSet<(u64, u64)> {
        let mut out = BTreeSet::new();
        for (&k, ids) in &self.0 {
            match ids {
                Ids::One(x) => {
                    out.insert((k, *x));
                }
                Ids::Many(v) => {
                    assert!(v.len() > 1 && v.iter().is_sorted(), "index list {v:?}");
                    out.extend(v.iter().map(|&x| (k, x)));
                }
            }
        }
        out
    }
}

/// The UDP and TCP tables (`V_udbinfo`, `V_tcbinfo`).
pub static UDB: SpinLock<Table> = SpinLock::new(Table::new(None));
pub static TCB: SpinLock<Table> = SpinLock::new(Table::new(Some(&TCB_HASH)));
/// The raw sockets' (`V_ripcbinfo`).
pub static RIPCB: SpinLock<Table> = SpinLock::new(Table::new(None));
/// TCP's connected PCBs, read by its input without [`TCB`]'s lock.
pub(crate) static TCB_HASH: crate::pcbhash::Exact = crate::pcbhash::Exact::new();

/// The table of `proto`.
#[must_use]
pub fn table(proto: Proto) -> &'static SpinLock<Table> {
    match proto {
        Proto::Udp => &UDB,
        Proto::Tcp => &TCB,
        Proto::Raw(_) => &RIPCB,
    }
}

/// Which range an ephemeral port comes from (`IP_PORTRANGE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Range {
    Default,
    High,
    Low,
}

/// The wildcard cost of a mapped PCB in an IPv4 lookup
/// (`INP_LOOKUP_MAPPED_PCB_COST`).
const MAPPED_COST: u32 = 3;

/// Ids for sockets and their PCBs: unique and increasing, and taken
/// without a table's lock.
static NEXT_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// A new socket's id (its PCB's too).
pub(crate) fn reserve_id() -> u64 {
    // Relaxed: only unique; `order` takes them in any order.
    NEXT_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

impl Table {
    /// `in_pcballoc`: `so`'s PCB, unbound; then `init` on the PCB before anything can look it
    /// up (`syncache_socket` filling in a connection's addresses), and
    /// into the lookups as it then stands: one hold of the table.
    pub(crate) fn alloc_with(
        &mut self,
        so: &Arc<Socket>,
        uid: u32,
        jail: Option<Arc<JailNet>>,
        init: impl FnOnce(&mut Pcb),
    ) {
        use core::sync::atomic::Ordering::Relaxed;
        let (vflag, mut flags) = match so.family {
            Family::Inet => (INP_IPV4, 0),
            Family::Inet6 => {
                // Relaxed: a tunable.
                if tune::V6ONLY.load(Relaxed) != 0 {
                    (INP_IPV6PROTO | INP_IPV6, inp::IPV6_V6ONLY)
                } else {
                    (INP_IPV6PROTO | INP_IPV6 | INP_IPV4, 0)
                }
            }
        };
        // Relaxed: a setting.
        if so.family == Family::Inet6
            && crate::state::of(&so.vnet)
                .conf6
                .auto_flowlabel
                .load(Relaxed)
                != 0
        {
            flags |= inp::IN6P_AUTOFLOWLABEL;
        }
        self.gencnt += 1;
        // Ids only grow: almost always at the end.
        if self.order.back().is_none_or(|&b| b < so.id) {
            self.order.push_back(so.id);
        } else if let Err(i) = self.order.binary_search(&so.id) {
            self.order.insert(i, so.id);
        }
        self.pcbs.insert(
            so.id,
            Box::new(Pcb {
                so: Arc::downgrade(so),
                vnet: Arc::clone(&so.vnet),
                family: so.family,
                vflag,
                flags,
                flags2: 0,
                laddr: ANY,
                faddr: ANY,
                lport: 0,
                fport: 0,
                zone: 0,
                hashed: false,
                uid,
                jail,
                gencnt: self.gencnt,
                tw_until: None,
                ip_p: match so.proto {
                    Proto::Raw(p) => p,
                    _ => 0,
                },
                flow: 0,
                idx: None,
                conn: None,
            }),
        );
        if let Some(p) = self.pcbs.get_mut(&so.id) {
            init(p);
            if p.hashed {
                self.reindex(so.id);
            }
        }
        #[cfg(test)]
        self.check_indices();
    }

    /// `in_pcbfree`.
    pub(crate) fn free(&mut self, id: u64) {
        if let Some(p) = self.pcbs.remove(&id) {
            self.unhash(p.conn.as_ref());
            self.unindex(id, p.idx);
            self.forget();
            self.gencnt += 1;
        }
        #[cfg(test)]
        self.check_indices();
    }

    /// The PCB `id`.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&Pcb> {
        self.pcbs.get(&id).map(|p| &**p)
    }

    /// The PCB `id`, to change: the lookup indices follow its addresses
    /// and ports when the guard goes.
    pub(crate) fn get_mut(&mut self, id: u64) -> Option<PcbMut<'_>> {
        self.pcbs
            .contains_key(&id)
            .then_some(PcbMut { table: self, id })
    }

    /// PCB `id`'s `inp_vflag`, which no index depends on.
    fn vflag_mut(&mut self, id: u64) -> Option<&mut u8> {
        self.pcbs.get_mut(&id).map(|p| &mut p.vflag)
    }

    /// Every PCB, in PCB order.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Pcb> {
        self.order
            .iter()
            .filter_map(|id| self.pcbs.get(id).map(|p| &**p))
    }

    /// A PCB left the map: its id in `order` is dead, and goes when it
    /// reaches the front, or when the dead are half of the list.
    fn forget(&mut self) {
        self.dead += 1;
        while let Some(&f) = self.order.front()
            && !self.pcbs.contains_key(&f)
        {
            self.order.pop_front();
            self.dead -= 1;
        }
        if self.dead > 32 && self.dead * 2 > self.order.len() {
            let pcbs = &self.pcbs;
            self.order.retain(|id| pcbs.contains_key(id));
            self.dead = 0;
        }
    }

    /// Every PCB, newest first (`ipi_listhead`'s order), expired
    /// `TIME_WAIT` ones reaped first.
    pub fn iter(&mut self) -> impl Iterator<Item = (&u64, &Pcb)> {
        self.reap();
        // A socket gone without a close (a kernel bug, or a test) leaves
        // its PCB behind; it goes here.
        self.remove_where(|p| p.tw_until.is_none() && p.so.strong_count() == 0);
        let pcbs = &self.pcbs;
        self.order
            .iter()
            .rev()
            .filter_map(move |id| pcbs.get(id).map(|p| (id, &**p)))
    }

    /// Drops the PCBs whose `TIME_WAIT` has ended.
    pub(crate) fn reap(&mut self) {
        let now = crate::now();
        if now < self.next_reap {
            return;
        }
        self.remove_where(|p| p.tw_until.is_some_and(|t| t <= now));
        self.next_reap = self
            .pcbs
            .values()
            .filter_map(|p| p.tw_until)
            .min()
            .unwrap_or(u64::MAX);
        self.gencnt += 1;
    }

    /// Removes the PCBs `gone` picks, from the indices too.
    fn remove_where(&mut self, gone: impl Fn(&Pcb) -> bool) {
        let ids: alloc::vec::Vec<u64> = self
            .pcbs
            .iter()
            .filter_map(|(&id, p)| gone(p).then_some(id))
            .collect();
        for id in ids {
            if let Some(p) = self.pcbs.remove(&id) {
                self.unhash(p.conn.as_ref());
                self.unindex(id, p.idx);
                self.forget();
            }
        }
    }

    /// Takes a PCB's entry out of the connected hash.
    fn unhash(&self, c: Option<&crate::pcbhash::Conn>) {
        if let (Some(h), Some(c)) = (self.hash, c) {
            h.remove(c);
        }
    }

    /// Takes `id` out of the indices at `at`.
    fn unindex(&mut self, id: u64, at: Option<Indexed>) {
        if let Some(i) = at {
            self.ports.remove(port_key(i.vnet, i.lport), id);
            if i.connected {
                self.exact.remove(ports_key(i.vnet, i.lport, i.fport), id);
            } else {
                self.wild.remove(port_key(i.vnet, i.lport), id);
            }
        }
    }

    /// Moves PCB `id` to where its addresses and ports now put it in the
    /// indices (`in_pcbrehash`).
    fn reindex(&mut self, id: u64) {
        let Some(p) = self.pcbs.get_mut(&id) else {
            return;
        };
        // The connected hash follows the PCB's addresses, ports and
        // flags (`in_pcbrehash`).
        if let Some(h) = self.hash {
            let want = (p.hashed && !p.wild()).then(|| crate::pcbhash::Conn {
                id,
                vnet: p.vnet.id,
                lport: p.lport,
                fport: p.fport,
                laddr: p.laddr,
                faddr: p.faddr,
                vflag: p.vflag,
                so: p.so.clone(),
            });
            match (&p.conn, want) {
                (None, None) => {}
                (was, Some(c)) => {
                    h.set(was.as_ref(), c.clone());
                    p.conn = Some(c);
                }
                (Some(w), None) => {
                    h.remove(w);
                    p.conn = None;
                }
            }
        }
        let now = p.hashed.then(|| Indexed {
            vnet: p.vnet.id,
            lport: p.lport,
            fport: p.fport,
            connected: !p.wild(),
        });
        if now == p.idx {
            return;
        }
        let was = core::mem::replace(&mut p.idx, now);
        self.unindex(id, was);
        if let Some(i) = now {
            self.ports.insert(port_key(i.vnet, i.lport), id);
            if i.connected {
                self.exact.insert(ports_key(i.vnet, i.lport, i.fport), id);
            } else {
                self.wild.insert(port_key(i.vnet, i.lport), id);
            }
        }
    }

    /// Tests: the indices hold exactly what the PCBs say they should.
    #[cfg(test)]
    fn check_indices(&self) {
        let mut ports = BTreeSet::new();
        let mut exact = BTreeSet::new();
        let mut wild = BTreeSet::new();
        for (&id, p) in &self.pcbs {
            if p.hashed {
                ports.insert((port_key(p.vnet.id, p.lport), id));
                if p.wild() {
                    wild.insert((port_key(p.vnet.id, p.lport), id));
                } else {
                    exact.insert((ports_key(p.vnet.id, p.lport, p.fport), id));
                }
            }
        }
        // PCB order: every PCB once, sorted, and the dead counted.
        assert!(self.order.iter().is_sorted_by(|a, b| a < b), "order sorted");
        let live = self
            .order
            .iter()
            .filter(|id| self.pcbs.contains_key(id))
            .count();
        assert_eq!(live, self.pcbs.len(), "every PCB in order");
        assert_eq!(self.order.len() - live, self.dead, "dead ids counted");
        assert_eq!(ports, self.ports.all(), "port index");
        assert_eq!(exact, self.exact.all(), "exact index");
        assert_eq!(wild, self.wild.all(), "wildcard index");
        // The connected hash has each connected PCB, as it is now.
        if let Some(h) = self.hash {
            for (&id, p) in &self.pcbs {
                let want = p.hashed && !p.wild();
                assert_eq!(p.conn.is_some(), want, "pcb {id} in the connected hash");
                if let Some(c) = &p.conn {
                    assert!(h.holds(c), "pcb {id}'s entry published");
                    assert!(c.laddr == p.laddr && c.faddr == p.faddr && c.vflag == p.vflag);
                }
            }
        }
    }

    /// The hashed PCBs bound to `lport` in `vnet`, in PCB order.
    fn on_port(&self, vnet: u32, lport: u16) -> impl Iterator<Item = (u64, &Pcb)> {
        self.ports
            .ids(port_key(vnet, lport))
            .filter_map(|id| self.pcbs.get(&id).map(|p| (id, &**p)))
    }

    /// The hashed unconnected PCBs bound to `lport` in `vnet`, in PCB
    /// order.
    fn on_port_wild(&self, vnet: u32, lport: u16) -> impl Iterator<Item = &Pcb> {
        self.wild
            .ids(port_key(vnet, lport))
            .filter_map(|id| self.pcbs.get(&id).map(|p| &**p))
    }

    /// The hashed connected PCBs with ports `lport` and `fport` in
    /// `vnet`, in PCB order.
    fn on_ports(&self, vnet: u32, lport: u16, fport: u16) -> impl Iterator<Item = &Pcb> {
        self.exact
            .ids(ports_key(vnet, lport, fport))
            .filter_map(|id| self.pcbs.get(&id).map(|p| &**p))
    }

    /// `in_pcbdrop` and `in_pcbremhash`: out of the lookups, its port
    /// free, listed until its socket goes.
    pub(crate) fn drop_hash(&mut self, id: u64) {
        if let Some(mut p) = self.get_mut(id) {
            p.hashed = false;
            p.flags |= inp::DROPPED;
        }
    }

    // --- Lookups ---

    /// `in_pcblookup_local`: a PCB bound to `laddr:lport` (IPv4); with
    /// `wildcard`, the best match counting wildcards (other than
    /// `exclude`).
    fn local4(
        &self,
        vnet: u32,
        laddr: [u8; 4],
        lport: u16,
        wildcard: bool,
        exclude: u64,
        jail: &Option<Arc<JailNet>>,
    ) -> Option<&Pcb> {
        let laddr_any = laddr == [0; 4];
        if !wildcard {
            return self.on_port(vnet, lport).find_map(|(id, p)| {
                (id != exclude
                    && p.vnet.id == vnet
                    && p.hashed
                    && p.v4()
                    && p.wild()
                    && p.laddr4() == laddr
                    && p.lport == lport
                    && same_jail(&p.jail, jail, Af::Inet))
                .then_some(p)
            });
        }
        let mut best = None;
        let mut matchwild = 3 + MAPPED_COST;
        for (id, p) in self.on_port(vnet, lport) {
            if id == exclude
                || p.vnet.id != vnet
                || !p.hashed
                || p.lport != lport
                || !p.v4()
                || !same_jail(&p.jail, jail, Af::Inet)
            {
                continue;
            }
            let mut w = 0;
            if p.v6() {
                w += MAPPED_COST;
            }
            if p.faddr4() != [0; 4] {
                w += 1;
            }
            if p.laddr4() != [0; 4] {
                if laddr_any {
                    w += 1;
                } else if p.laddr4() != laddr {
                    continue;
                }
            } else if !laddr_any {
                w += 1;
            }
            if w < matchwild {
                best = Some(p);
                matchwild = w;
                if w == 0 {
                    break;
                }
            }
        }
        best
    }

    /// `in6_pcblookup_local`.
    fn local6(
        &self,
        vnet: u32,
        laddr: &In6,
        lport: u16,
        wildcard: bool,
        exclude: u64,
        jail: &Option<Arc<JailNet>>,
    ) -> Option<&Pcb> {
        let laddr_any = is_unspecified(laddr);
        if !wildcard {
            return self.on_port(vnet, lport).find_map(|(id, p)| {
                (id != exclude
                    && p.vnet.id == vnet
                    && p.hashed
                    && p.v6()
                    && p.wild()
                    && p.laddr == *laddr
                    && p.lport == lport
                    && same_jail(&p.jail, jail, Af::Inet6))
                .then_some(p)
            });
        }
        let mut best = None;
        let mut matchwild = 3;
        for (id, p) in self.on_port(vnet, lport) {
            if id == exclude
                || p.vnet.id != vnet
                || !p.hashed
                || p.lport != lport
                || !p.v6()
                || !same_jail(&p.jail, jail, Af::Inet6)
            {
                continue;
            }
            let mut w = 0;
            if !p.wild() {
                w += 1;
            }
            if !is_unspecified(&p.laddr) {
                if laddr_any {
                    w += 1;
                } else if p.laddr != *laddr {
                    continue;
                }
            } else if !laddr_any {
                w += 1;
            }
            if w < matchwild {
                best = Some(p);
                matchwild = w;
                if w == 0 {
                    break;
                }
            }
        }
        best
    }

    /// `in_pcblookup_hash_locked` for IPv4: the connected PCB for the
    /// four-tuple, else (with `wildcard`) the unconnected one bound to
    /// `laddr` or the wildcard, an IPv4 one before a mapped IPv6 one.
    #[must_use]
    pub fn lookup4(
        &self,
        vnet: u32,
        faddr: [u8; 4],
        fport: u16,
        laddr: [u8; 4],
        lport: u16,
        wildcard: bool,
    ) -> Option<&Pcb> {
        let exact = self.on_ports(vnet, lport, fport).find(|p| {
            p.vnet.id == vnet
                && p.hashed
                && p.v4()
                && !p.wild()
                && p.faddr4() == faddr
                && p.fport == fport
                && p.laddr4() == laddr
                && p.lport == lport
        });
        if exact.is_some() || !wildcard {
            return exact;
        }
        self.lookup4_listener(vnet, laddr, lport)
    }

    /// The unconnected PCB bound to `laddr` or the wildcard on `lport`,
    /// an IPv4 one before a mapped IPv6 one: [`Table::lookup4`] without
    /// the connected PCBs, for a segment whose connection has just gone.
    #[must_use]
    pub fn lookup4_listener(&self, vnet: u32, laddr: [u8; 4], lport: u16) -> Option<&Pcb> {
        // A jail's socket comes first (a jailed exact match at once, then a jailed wildcard),
        // and only for the addresses of its jail; then the others (`in_pcblookup_hash_wild_locked`).
        let (mut exact_l, mut wild, mut wild_mapped, mut jail_wild) = (None, None, None, None);
        for p in self.on_port_wild(vnet, lport) {
            if p.vnet.id != vnet || !p.hashed || !p.v4() || !p.wild() || p.lport != lport {
                continue;
            }
            let injail = p.jail.as_ref().is_some_and(|j| j.restricted(Af::Inet));
            if injail
                && p.jail
                    .as_ref()
                    .is_some_and(|j| !j.allows(Af::Inet, &from_v4(laddr)))
            {
                continue;
            }
            if p.laddr4() == laddr {
                if injail {
                    return Some(p);
                }
                if exact_l.is_none() {
                    exact_l = Some(p);
                }
            } else if p.laddr4() == [0; 4] {
                if p.vflag & INP_IPV6PROTO != 0 {
                    wild_mapped = Some(p);
                } else if injail {
                    jail_wild = Some(p);
                } else {
                    wild = Some(p);
                }
            }
        }
        jail_wild.or(exact_l).or(wild).or(wild_mapped)
    }

    /// `in6_pcblookup_hash_locked`.
    #[must_use]
    pub fn lookup6(
        &self,
        vnet: u32,
        faddr: &In6,
        fport: u16,
        laddr: &In6,
        lport: u16,
        wildcard: bool,
    ) -> Option<&Pcb> {
        let exact = self.on_ports(vnet, lport, fport).find(|p| {
            p.vnet.id == vnet
                && p.hashed
                && p.v6()
                && !p.wild()
                && p.faddr == *faddr
                && p.fport == fport
                && p.laddr == *laddr
                && p.lport == lport
        });
        if exact.is_some() || !wildcard {
            return exact;
        }
        self.lookup6_listener(vnet, laddr, lport)
    }

    /// [`Table::lookup4_listener`] for IPv6.
    #[must_use]
    pub fn lookup6_listener(&self, vnet: u32, laddr: &In6, lport: u16) -> Option<&Pcb> {
        let (mut exact_l, mut wild, mut jail_wild) = (None, None, None);
        for p in self.on_port_wild(vnet, lport) {
            if p.vnet.id != vnet || !p.hashed || !p.v6() || !p.wild() || p.lport != lport {
                continue;
            }
            let injail = p.jail.as_ref().is_some_and(|j| j.restricted(Af::Inet6));
            if injail && p.jail.as_ref().is_some_and(|j| !j.allows(Af::Inet6, laddr)) {
                continue;
            }
            if p.laddr == *laddr {
                if injail {
                    return Some(p);
                }
                if exact_l.is_none() {
                    exact_l = Some(p);
                }
            } else if is_unspecified(&p.laddr) {
                if injail {
                    jail_wild = Some(p);
                } else {
                    wild = Some(p);
                }
            }
        }
        jail_wild.or(exact_l).or(wild)
    }

    /// The socket a packet from `src` to `dst` reaches (`family` the
    /// packet's), and its PCB's `inp_flags`.
    #[must_use]
    pub fn deliver(
        &self,
        vnet: u32,
        family: Family,
        src: &Sockaddr,
        dst: &Sockaddr,
    ) -> Option<(Arc<Socket>, i32, i32, Family)> {
        let p = match family {
            Family::Inet => self.lookup4(
                vnet,
                v4_of(&src.addr),
                src.port,
                v4_of(&dst.addr),
                dst.port,
                true,
            ),
            Family::Inet6 => self.lookup6(vnet, &src.addr, src.port, &dst.addr, dst.port, true),
        }?;
        if p.tw_until.is_some() {
            return None;
        }
        p.socket().map(|s| (s, p.flags, p.flags2, p.family))
    }

    // --- Binding ---

    /// `in_pcbbind_avail`: whether `me` may bind `laddr:lport`.
    #[allow(clippy::too_many_arguments, reason = "in_pcbbind_avail's")]
    fn avail4(
        &self,
        me: &Pcb,
        id: u64,
        laddr: [u8; 4],
        lport: u16,
        sooptions: i32,
        wildcard: bool,
        cred: &Cred,
        so_type_stream: bool,
    ) -> Result<(), Errno> {
        let mut reuseport = sooptions & SO_REUSEPORT;
        let mut reuseport_lb = sooptions & SO_REUSEPORT_LB;
        if is_multicast4(&laddr) {
            if sooptions & (SO_REUSEADDR | SO_REUSEPORT) != 0 {
                reuseport = SO_REUSEADDR | SO_REUSEPORT;
            }
            if sooptions & (SO_REUSEADDR | SO_REUSEPORT_LB) != 0 {
                reuseport_lb = SO_REUSEADDR | SO_REUSEPORT_LB;
            }
        } else if laddr != [0; 4]
            && me.flags & inp::BINDANY == 0
            && !me
                .vnet
                .net
                .lock()
                .is_local(Family::Inet, &from_v4(laddr), 0)
        {
            return Err(Errno::EADDRNOTAVAIL);
        }
        if lport == 0 {
            return Ok(());
        }
        reserved(lport, cred)?;
        if !is_multicast4(&laddr) && !cred.reuseport {
            // Another user's binding of the port is refused, unless it
            // is a connected stream's (a unique four-tuple).
            if let Some(t) = self.local4(me.vnet.id, laddr, lport, true, id, &cred.jail)
                && (!so_type_stream || t.wild())
                && me.uid != t.uid
            {
                return Err(Errno::EADDRINUSE);
            }
        }
        if let Some(t) = self.local4(me.vnet.id, laddr, lport, wildcard, id, &cred.jail)
            && (reuseport | reuseport_lb) & so_options_of(t) == 0
            && (laddr != [0; 4]
                || t.laddr4() != [0; 4]
                || me.vflag & INP_IPV6PROTO == 0
                || t.vflag & INP_IPV6PROTO == 0)
        {
            return Err(Errno::EADDRINUSE);
        }
        Ok(())
    }

    /// `in6_pcbbind_avail`.
    #[allow(clippy::too_many_arguments, reason = "in6_pcbbind_avail's")]
    fn avail6(
        &self,
        me: &Pcb,
        id: u64,
        laddr: &In6,
        zone: u32,
        lport: u16,
        sooptions: i32,
        wildcard: bool,
        cred: &Cred,
        so_type_stream: bool,
    ) -> Result<(), Errno> {
        let mut reuseport = sooptions & SO_REUSEPORT;
        let mut reuseport_lb = sooptions & SO_REUSEPORT_LB;
        if is_multicast6(laddr) {
            if sooptions & (SO_REUSEADDR | SO_REUSEPORT) != 0 {
                reuseport = SO_REUSEADDR | SO_REUSEPORT;
            }
            if sooptions & (SO_REUSEADDR | SO_REUSEPORT_LB) != 0 {
                reuseport_lb = SO_REUSEADDR | SO_REUSEPORT_LB;
            }
        } else if !is_unspecified(laddr)
            && me.flags & inp::BINDANY == 0
            && !me.vnet.net.lock().is_local(Family::Inet6, laddr, zone)
        {
            return Err(Errno::EADDRNOTAVAIL);
        }
        if lport == 0 {
            return Ok(());
        }
        reserved(lport, cred)?;
        let dual = me.flags & inp::IPV6_V6ONLY == 0 && is_unspecified(laddr);
        if !is_multicast6(laddr) && !cred.reuseport {
            if let Some(t) = self.local6(me.vnet.id, laddr, lport, true, id, &cred.jail)
                && (!so_type_stream || t.wild())
                && me.uid != t.uid
            {
                return Err(Errno::EADDRINUSE);
            }
            if dual
                && let Some(t) = self.local4(me.vnet.id, [0; 4], lport, true, id, &cred.jail)
                && (!so_type_stream || t.wild())
                && me.uid != t.uid
            {
                return Err(Errno::EADDRINUSE);
            }
        }
        if let Some(t) = self.local6(me.vnet.id, laddr, lport, wildcard, id, &cred.jail)
            && (reuseport | reuseport_lb) & so_options_of(t) == 0
        {
            return Err(Errno::EADDRINUSE);
        }
        if dual
            && let Some(t) = self.local4(me.vnet.id, [0; 4], lport, wildcard, id, &cred.jail)
            && (reuseport | reuseport_lb) & so_options_of(t) == 0
            && (t.laddr4() != [0; 4] || t.vflag & INP_IPV6PROTO != 0)
        {
            return Err(Errno::EADDRINUSE);
        }
        Ok(())
    }

    /// `in_pcb_lport_dest`: an ephemeral port for `id`, from the range
    /// its `IP_PORTRANGE` names, unused with `laddr` (and, for a
    /// connect, with the destination `dst`).
    fn ephemeral(
        &mut self,
        id: u64,
        laddr: &In6,
        dst: Option<&Sockaddr>,
        wildcard: bool,
        cred: &Cred,
    ) -> Result<u16, Errno> {
        use core::sync::atomic::Ordering::Relaxed;
        let me = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        let vn = me.vnet.id;
        let range = if me.flags & inp::HIGHPORT != 0 {
            Range::High
        } else if me.flags & inp::LOWPORT != 0 {
            Range::Low
        } else {
            Range::Default
        };
        let (first, last, slot) = match range {
            Range::High => (tune::HIFIRST.load(Relaxed), tune::HILAST.load(Relaxed), 1),
            Range::Low => {
                if !cred.reservedport {
                    return Err(Errno::EACCES);
                }
                (tune::LOWFIRST.load(Relaxed), tune::LOWLAST.load(Relaxed), 2)
            }
            Range::Default => (tune::FIRST.load(Relaxed), tune::LAST.load(Relaxed), 0),
        };
        let clamp = |v: i32| u16::try_from(v.clamp(1, 65535)).unwrap_or(1);
        let (first, last) = (clamp(first), clamp(last));
        let (first, last) = if first > last {
            (last, first)
        } else {
            (first, last)
        };
        let v4only = me.vflag & (INP_IPV4 | INP_IPV6) == INP_IPV4;
        let v6 = me.vflag & INP_IPV6 != 0;
        let dual = me.vflag & INP_IPV4 != 0;
        let span = u32::from(last - first);
        if tune::RANDOMIZED.load(Relaxed) != 0 && span > 0 {
            let off = u16::try_from(crate::random() % span).unwrap_or(0);
            self.last[slot] = first + off;
        }
        let mut count = i64::from(span);
        loop {
            if count < 0 {
                return Err(Errno::EADDRNOTAVAIL);
            }
            count -= 1;
            let next = self.last[slot].wrapping_add(1);
            self.last[slot] = if next < first || next > last {
                first
            } else {
                next
            };
            let lport = self.last[slot];
            let taken = match dst {
                Some(d) if v4only || d.family == Family::Inet => self
                    .lookup4(vn, v4_of(&d.addr), d.port, v4_of(laddr), lport, wildcard)
                    .is_some(),
                Some(d) => self
                    .lookup6(vn, &d.addr, d.port, laddr, lport, wildcard)
                    .is_some(),
                None if v6 => {
                    self.local6(vn, laddr, lport, wildcard, id, &cred.jail)
                        .is_some()
                        || (dual
                            && self
                                .local4(vn, v4_of(laddr), lport, wildcard, id, &cred.jail)
                                .is_some())
                }
                None => self
                    .local4(vn, v4_of(laddr), lport, wildcard, id, &cred.jail)
                    .is_some(),
            };
            if !taken {
                return Ok(lport);
            }
        }
    }

    /// `in_pcbbind` and `in6_pcbbind` for the socket `so`: to `sa`'s
    /// address and port, a port of 0 an ephemeral one. An `AF_INET6`
    /// socket bound to a mapped address becomes an IPv4 one; bound to
    /// the wildcard without `IPV6_V6ONLY`, it takes IPv4 too.
    ///
    /// # Errors
    ///
    /// See [`Socket::bind`].
    pub(crate) fn bind(
        &mut self,
        so: &Socket,
        sa: &Sockaddr,
        cred: &Cred,
        sooptions: i32,
    ) -> Result<(), Errno> {
        self.reap();
        let id = so.id;
        let tcp = so.proto == Proto::Tcp;
        let me = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        if me.lport != 0 || !is_unspecified(&me.laddr) || me.flags & inp::DROPPED != 0 {
            return Err(Errno::EINVAL);
        }
        let wildcard = sooptions & (SO_REUSEADDR | SO_REUSEPORT | SO_REUSEPORT_LB) == 0;
        let saved = me.vflag;
        // A jailed socket binds the address of its jail that stands for the one asked
        // (`prison_local_ip4`, `prison_local_ip6`): the primary for the wildcard of a
        // one-address jail and for loopback.
        let mut sa = *sa;
        if let Some(j) = &cred.jail {
            let v6only = me.flags & inp::IPV6_V6ONLY != 0;
            let af = if so.family == Family::Inet || (!v6only && is_v4mapped(&sa.addr)) {
                Af::Inet
            } else {
                Af::Inet6
            };
            j.local(af, &mut sa.addr, v6only)?;
        }
        let sa = &sa;
        match so.family {
            Family::Inet => {
                let a = v4_of(&sa.addr);
                if tcp && is_multicast4(&a) {
                    return Err(Errno::EAFNOSUPPORT);
                }
                self.bind4(id, a, sa.port, sooptions, wildcard, cred, tcp)
            }
            Family::Inet6 => {
                if tcp && is_multicast6(&sa.addr) {
                    return Err(Errno::EAFNOSUPPORT);
                }
                let v6only = me.flags & inp::IPV6_V6ONLY != 0;
                let vflag = self.vflag_mut(id).ok_or(Errno::EINVAL)?;
                *vflag = (*vflag & !INP_IPV4) | INP_IPV6;
                let r = if !v6only && is_unspecified(&sa.addr) {
                    *vflag |= INP_IPV4;
                    self.bind6(id, sa, sooptions, wildcard, cred, tcp)
                } else if !v6only && is_v4mapped(&sa.addr) {
                    let a = v4_of(&sa.addr);
                    if tcp && is_multicast4(&a) {
                        Err(Errno::EAFNOSUPPORT)
                    } else {
                        *vflag = (*vflag | INP_IPV4) & !INP_IPV6;
                        self.bind4(id, a, sa.port, sooptions, wildcard, cred, tcp)
                    }
                } else if is_v4mapped(&sa.addr) {
                    // An IPv6-only socket has no mapped addresses.
                    Err(Errno::EADDRNOTAVAIL)
                } else {
                    self.bind6(id, sa, sooptions, wildcard, cred, tcp)
                };
                if r.is_err()
                    && let Some(vflag) = self.vflag_mut(id)
                {
                    *vflag = saved;
                }
                r
            }
        }
    }

    #[allow(clippy::too_many_arguments, reason = "in_pcbbind_setup's")]
    fn bind4(
        &mut self,
        id: u64,
        laddr: [u8; 4],
        port: u16,
        sooptions: i32,
        wildcard: bool,
        cred: &Cred,
        tcp: bool,
    ) -> Result<(), Errno> {
        let me = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        self.avail4(me, id, laddr, port, sooptions, wildcard, cred, tcp)?;
        let lport = if port == 0 {
            self.ephemeral(id, &from_v4(laddr), None, wildcard, cred)?
        } else {
            port
        };
        let mut p = self.get_mut(id).ok_or(Errno::EINVAL)?;
        p.laddr = from_v4(laddr);
        p.lport = lport;
        p.hashed = true;
        if port == 0 {
            p.flags |= inp::ANONPORT;
        }
        p.flags |= inp::INHASHLIST;
        Ok(())
    }

    fn bind6(
        &mut self,
        id: u64,
        sa: &Sockaddr,
        sooptions: i32,
        wildcard: bool,
        cred: &Cred,
        tcp: bool,
    ) -> Result<(), Errno> {
        let zone = if crate::addr::is_linklocal6(&sa.addr) {
            if sa.scope == 0 {
                // `sa6_embedscope` with `ip6_use_defzone` 0.
                return Err(Errno::EINVAL);
            }
            sa.scope
        } else {
            0
        };
        let me = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        self.avail6(
            me, id, &sa.addr, zone, sa.port, sooptions, wildcard, cred, tcp,
        )?;
        let lport = if sa.port == 0 {
            self.ephemeral(id, &sa.addr, None, wildcard, cred)?
        } else {
            sa.port
        };
        let mut p = self.get_mut(id).ok_or(Errno::EINVAL)?;
        p.laddr = sa.addr;
        p.zone = zone;
        p.lport = lport;
        p.hashed = true;
        if sa.port == 0 {
            p.flags |= inp::ANONPORT;
        }
        p.flags |= inp::INHASHLIST;
        Ok(())
    }

    /// `in_pcbbind(inp, NULL)`: an ephemeral port on the wildcard address
    /// (an implicit bind before a send or `listen`). An `AF_INET6` socket
    /// takes IPv4 too unless `IPV6_V6ONLY`.
    pub(crate) fn bind_anon(&mut self, so: &Socket, cred: &Cred) -> Result<(), Errno> {
        self.reap();
        let id = so.id;
        let sooptions = so.so_options();
        let wildcard = sooptions & (SO_REUSEADDR | SO_REUSEPORT | SO_REUSEPORT_LB) == 0;
        let laddr = {
            let mut p = self.get_mut(id).ok_or(Errno::EINVAL)?;
            if p.lport != 0 {
                return Ok(());
            }
            if so.family == Family::Inet6 && is_unspecified(&p.laddr) && p.vflag & INP_IPV6 != 0 {
                p.vflag &= !INP_IPV4;
                if p.flags & inp::IPV6_V6ONLY == 0 {
                    p.vflag |= INP_IPV4;
                }
            }
            p.laddr
        };
        let lport = self.ephemeral(id, &laddr, None, wildcard, cred)?;
        let mut p = self.get_mut(id).ok_or(Errno::EINVAL)?;
        p.lport = lport;
        p.hashed = true;
        p.flags |= inp::ANONPORT | inp::INHASHLIST;
        Ok(())
    }

    // --- Connecting ---

    /// `in_pcbconnect` and `in6_pcbconnect` (with the `AF_INET6`
    /// protocols' mapped-address handling): sets the foreign address,
    /// choosing the local one by route and an ephemeral port if unbound.
    /// Returns the destination as the PCB now holds it (IPv4 for a mapped
    /// one).
    ///
    /// # Errors
    ///
    /// `EINVAL` (mapped with `IPV6_V6ONLY`), `EAFNOSUPPORT` (a family the
    /// PCB cannot take), `EADDRNOTAVAIL` (port 0), `ENETUNREACH` or
    /// `EHOSTUNREACH` (no route), `EADDRINUSE` (the four-tuple taken).
    pub(crate) fn connect(
        &mut self,
        so: &Socket,
        dst: &Sockaddr,
        cred: &Cred,
    ) -> Result<Sockaddr, Errno> {
        self.reap();
        let id = so.id;
        let me = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        let saved = me.vflag;
        let unbound = me.lport == 0;
        let r = match so.family {
            Family::Inet => self.connect4(id, dst, cred),
            Family::Inet6 => {
                if is_v4mapped(&dst.addr) {
                    if me.flags & inp::IPV6_V6ONLY != 0 {
                        return Err(Errno::EINVAL);
                    }
                    if me.vflag & INP_IPV4 == 0 {
                        return Err(Errno::EAFNOSUPPORT);
                    }
                    let vflag = self.vflag_mut(id).ok_or(Errno::EINVAL)?;
                    *vflag = (*vflag | INP_IPV4) & !INP_IPV6;
                    self.connect4(id, &dst.unmapped(), cred)
                } else {
                    if me.vflag & INP_IPV6 == 0 {
                        return Err(Errno::EAFNOSUPPORT);
                    }
                    let vflag = self.vflag_mut(id).ok_or(Errno::EINVAL)?;
                    *vflag = (*vflag & !INP_IPV4) | INP_IPV6;
                    self.connect6(id, dst, cred)
                }
            }
        };
        if r.is_err()
            && unbound
            && self.get(id).is_some_and(|p| p.lport == 0)
            && let Some(vflag) = self.vflag_mut(id)
        {
            *vflag = saved;
        }
        r
    }

    fn connect4(&mut self, id: u64, dst: &Sockaddr, cred: &Cred) -> Result<Sockaddr, Errno> {
        if dst.port == 0 {
            return Err(Errno::EADDRNOTAVAIL);
        }
        let mut faddr = v4_of(&dst.addr);
        if let Some(j) = &cred.jail {
            let mut a = from_v4(faddr);
            j.remote(Af::Inet, &mut a)?;
            faddr = v4_of(&a);
        }
        // `in_broadcast` covers the wildcard too; without
        // `connect_inaddr_wild` (0 since 15.0) neither is reachable.
        if faddr == [0; 4] || is_broadcast4(&faddr) {
            return Err(Errno::ENETUNREACH);
        }
        let me = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        let laddr = if me.laddr4() == [0; 4] {
            let (src, _) = me
                .vnet
                .net
                .lock()
                .source(Family::Inet, &from_v4(faddr), 0)?;
            v4_of(&jail_source(&cred.jail, Af::Inet, src)?)
        } else {
            me.laddr4()
        };
        let lport = if me.lport == 0 {
            self.ephemeral(id, &from_v4(laddr), Some(dst), true, cred)?
        } else {
            if self
                .lookup4(me.vnet.id, faddr, dst.port, laddr, me.lport, false)
                .is_some()
            {
                return Err(Errno::EADDRINUSE);
            }
            me.lport
        };
        let mut p = self.get_mut(id).ok_or(Errno::EINVAL)?;
        if p.lport == 0 {
            p.flags |= inp::ANONPORT;
        }
        p.faddr = from_v4(faddr);
        p.fport = dst.port;
        p.laddr = from_v4(laddr);
        p.lport = lport;
        p.hashed = true;
        p.flags |= inp::INHASHLIST;
        Ok(Sockaddr::v4(faddr, dst.port))
    }

    fn connect6(&mut self, id: u64, dst: &Sockaddr, cred: &Cred) -> Result<Sockaddr, Errno> {
        if dst.port == 0 {
            return Err(Errno::EADDRNOTAVAIL);
        }
        // `connect_in6addr_wild`: the unspecified address means `::1`.
        let faddr = if is_unspecified(&dst.addr) {
            LOOPBACK6
        } else {
            dst.addr
        };
        let zone = if crate::addr::is_linklocal6(&faddr) {
            dst.scope
        } else {
            0
        };
        let mut faddr = faddr;
        if let Some(j) = &cred.jail {
            j.remote(Af::Inet6, &mut faddr)?;
        }
        let target = Sockaddr::v6(faddr, dst.port, zone);
        let me = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        let (laddr, lzone) = if is_unspecified(&me.laddr) {
            let (a, z) = selectsrc6(me, &faddr, zone)?;
            (jail_source(&cred.jail, Af::Inet6, a)?, z)
        } else {
            (me.laddr, me.zone)
        };
        if self
            .lookup6(me.vnet.id, &faddr, dst.port, &laddr, me.lport, false)
            .is_some()
            && me.lport != 0
        {
            return Err(Errno::EADDRINUSE);
        }
        let lport = if me.lport == 0 {
            self.ephemeral(id, &laddr, Some(&target), true, cred)?
        } else {
            me.lport
        };
        let mut p = self.get_mut(id).ok_or(Errno::EINVAL)?;
        if p.lport == 0 {
            p.flags |= inp::ANONPORT;
        }
        p.laddr = laddr;
        p.zone = lzone.max(zone);
        // `in6_pcbconnect`: a new flow label for the new flow.
        p.flow = if p.flags & inp::IN6P_AUTOFLOWLABEL != 0 {
            crate::random() & crate::ip6::FLOWLABEL_MASK
        } else {
            0
        };
        p.faddr = faddr;
        p.fport = dst.port;
        p.lport = lport;
        p.hashed = true;
        p.flags |= inp::INHASHLIST;
        Ok(target)
    }

    /// `in_pcbdisconnect`, `in6_pcbdisconnect`: out of the lookups, its
    /// addresses the wildcard (it keeps its port).
    pub(crate) fn disconnect(&mut self, id: u64) {
        if let Some(mut p) = self.get_mut(id) {
            p.hashed = false;
            p.flags &= !inp::INHASHLIST;
            p.laddr = ANY;
            p.faddr = ANY;
            p.fport = 0;
            p.flow = 0;
        }
    }

    /// The source a send from `id` to `dst` uses, and its port: the
    /// bound address, or the route's (`in_pcbladdr`, `in6_selectsrc`).
    pub(crate) fn source_for(&self, id: u64, dst: &Sockaddr) -> Result<Sockaddr, Errno> {
        let p = self.pcbs.get(&id).ok_or(Errno::EINVAL)?;
        match dst.family {
            Family::Inet => {
                let a = if p.laddr4() == [0; 4] {
                    let (src, _) = p.vnet.net.lock().source(Family::Inet, &dst.addr, 0)?;
                    v4_of(&jail_source(&p.jail, Af::Inet, src)?)
                } else {
                    // A send from a bound address still needs a route.
                    let _ = p.vnet.net.lock().lookup(Family::Inet, &dst.addr)?;
                    p.laddr4()
                };
                Ok(Sockaddr::v4(a, p.lport))
            }
            Family::Inet6 => {
                let (a, z) = if is_unspecified(&p.laddr) {
                    let (a, z) = selectsrc6(p, &dst.addr, dst.scope)?;
                    (jail_source(&p.jail, Af::Inet6, a)?, z)
                } else {
                    let n = p.vnet.net.lock();
                    if !crate::addr::is_linklocal6(&dst.addr) {
                        let _ = n.lookup(Family::Inet6, &dst.addr)?;
                    }
                    (p.laddr, p.zone)
                };
                Ok(Sockaddr::v6(a, p.lport, z))
            }
        }
    }

    /// `so`'s name: its family's form of the bound address (an
    /// `AF_INET6` socket's IPv4 one mapped).
    pub(crate) fn sockname(&self, so: &Socket) -> Sockaddr {
        let Some(p) = self.pcbs.get(&so.id) else {
            return blank(so.family);
        };
        name_of(so.family, p, &p.laddr, p.lport, p.zone)
    }

    /// `so`'s peer's name.
    pub(crate) fn peername(&self, so: &Socket) -> Result<Sockaddr, Errno> {
        let p = self.pcbs.get(&so.id).ok_or(Errno::ENOTCONN)?;
        Ok(name_of(so.family, p, &p.faddr, p.fport, p.zone))
    }

    /// The peer's name, the wildcard if none.
    pub(crate) fn peer_any(&self, so: &Socket) -> Sockaddr {
        self.peername(so).unwrap_or_else(|_| blank(so.family))
    }
}

/// `in6_selectsrc_socket` for PCB `me`'s socket and a destination
/// `dst` (with `zone`, 0 if it named none): the source, and the zone the
/// destination turns out in (the interface's, for an ambiguous
/// link-local one).
fn selectsrc6(me: &Pcb, dst: &In6, zone: u32) -> Result<(In6, u32), Errno> {
    let st = crate::state::of(&me.vnet);
    let o = me
        .socket()
        .map_or_else(crate::IpOpts::new, |s| s.inner.lock().ip);
    let req = crate::in6::SrcReq {
        dst: *dst,
        zone: u16::try_from(zone).unwrap_or(0),
        pktinfo: o.pktinfo6.map(|(a, i)| (a, u16::try_from(i).unwrap_or(0))),
        laddr: me.laddr,
        mif: u16::try_from(o.mif6).unwrap_or(0),
        oifp: 0,
        fib: 0,
        bindany: me.flags & inp::BINDANY != 0,
        prefer_tempaddr: o.prefer_tempaddr,
    };
    let n = me.vnet.net.lock();
    // A destination must be routable, as `in6_pcbladdr` finds.
    let (src, ifp) = crate::in6::selectsrc(&n, st, &req)?;
    let z = if zone == 0 && crate::in6::is_zoned(dst) {
        u32::from(ifp)
    } else if crate::in6::is_zoned(&src) || crate::in6::is_zoned(dst) {
        zone.max(u32::from(ifp))
    } else {
        0
    };
    Ok((src, z))
}

/// The wildcard name of `family`.
fn blank(family: Family) -> Sockaddr {
    match family {
        Family::Inet => Sockaddr::v4([0; 4], 0),
        Family::Inet6 => Sockaddr::v6(ANY, 0, 0),
    }
}

/// `a:port` as a socket of `family` names it.
fn name_of(family: Family, p: &Pcb, a: &In6, port: u16, zone: u32) -> Sockaddr {
    match family {
        Family::Inet => Sockaddr::v4(v4_of(a), port),
        Family::Inet6 if p.vflag & INP_IPV6 == 0 && p.vflag & INP_IPV4 != 0 => {
            // `in6_mapped_sockaddr`.
            Sockaddr::v4(v4_of(a), port).mapped()
        }
        Family::Inet6 => Sockaddr::v6(
            *a,
            port,
            if crate::addr::is_linklocal6(a) {
                zone
            } else {
                0
            },
        ),
    }
}

/// The `so_options` of a PCB's socket (none once it is gone, a
/// `TIME_WAIT` one's).
fn so_options_of(p: &Pcb) -> i32 {
    p.socket().map_or(0, |s| s.so_options())
}

/// A reserved port without `PRIV_NETINET_RESERVEDPORT` is `EACCES`
/// (`net.inet.ip.portrange.reservedlow` to `reservedhigh`).
fn reserved(lport: u16, cred: &Cred) -> Result<(), Errno> {
    use core::sync::atomic::Ordering::Relaxed;
    let p = i32::from(lport);
    if p <= tune::RESERVEDHIGH.load(Relaxed)
        && p >= tune::RESERVEDLOW.load(Relaxed)
        && !cred.reservedport
    {
        return Err(Errno::EACCES);
    }
    Ok(())
}

/// Sets or clears `inp_flags` bits.
pub(crate) fn set_flag(proto: Proto, id: u64, bit: i32, on: bool) {
    if let Some(mut p) = table(proto).lock().get_mut(id) {
        if on {
            p.flags |= bit;
        } else {
            p.flags &= !bit;
        }
    }
}

/// A PCB being changed ([`Table::get_mut`]): when it goes, the table
/// moves it in its lookup indices.
pub(crate) struct PcbMut<'a> {
    table: &'a mut Table,
    id: u64,
}

impl Deref for PcbMut<'_> {
    type Target = Pcb;

    fn deref(&self) -> &Pcb {
        self.table
            .pcbs
            .get(&self.id)
            .expect("PcbMut of a PCB in its table")
    }
}

impl DerefMut for PcbMut<'_> {
    fn deref_mut(&mut self) -> &mut Pcb {
        self.table
            .pcbs
            .get_mut(&self.id)
            .expect("PcbMut of a PCB in its table")
    }
}

impl Drop for PcbMut<'_> {
    fn drop(&mut self) {
        self.table.reindex(self.id);
        #[cfg(test)]
        self.table.check_indices();
    }
}
