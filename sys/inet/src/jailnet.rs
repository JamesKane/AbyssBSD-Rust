// SPDX-License-Identifier: BSD-2-Clause
//! A jail's address policy: the IPv4 and IPv6 addresses a jail may use.
//!
//! A prison without its own network stack that was given `ip4.addr` or
//! `ip6.addr` (or none at all, which is `ip4=disable`) may bind, connect
//! from and see only those addresses. The first of a list is the primary
//! address, which stands for the wildcard and loopback where one address
//! must be named; the rest are sorted. A jail that does not restrict a
//! family (`ip4=inherit`, or a jail with a network stack of its own) has
//! no list and passes every check.
//!
//! Behavior reference: sys/kern/kern_jail.c (`prison_ip_*`),
//! sys/netinet/in_jail.c, sys/netinet6/in6_jail.c.

use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::errno::Errno;
use net::addr::{In6, LOOPBACK6, is_unspecified, v4_of};
use sync::PreemptLock;

/// An address family of the policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Af {
    Inet,
    Inet6,
}

/// What a jail is allowed for one family.
#[derive(Clone, Debug, Default)]
struct Fam {
    /// `PR_IPn_USER`: the user restricted it (`ip4=new` or `disable`).
    user: bool,
    /// `PR_IPn`: restricted or disabled, now.
    restricted: bool,
    /// `PR_IPn_SADDRSEL`: source address selection, not the primary address.
    saddrsel: bool,
    /// The addresses, primary first and the rest sorted; `None` with
    /// `restricted` is "disabled".
    list: Option<Vec<In6>>,
}

#[derive(Debug, Default)]
struct State {
    v4: Fam,
    v6: Fam,
}

impl State {
    fn fam(&self, af: Af) -> &Fam {
        match af {
            Af::Inet => &self.v4,
            Af::Inet6 => &self.v6,
        }
    }

    fn fam_mut(&mut self, af: Af) -> &mut Fam {
        match af {
            Af::Inet => &mut self.v4,
            Af::Inet6 => &mut self.v6,
        }
    }
}

/// One prison's address policy (`pr_addrs`, `pr_flags & PR_IPn*`).
#[derive(Debug)]
pub struct JailNet {
    parent: Option<Arc<JailNet>>,
    /// The prison has a network stack of its own (`PR_VNET`): it ends the
    /// walks up the tree and is never restricted.
    own_vnet: bool,
    st: PreemptLock<State>,
}

/// The addresses compared as FreeBSD sorts them (host byte order for
/// IPv4, bytewise for IPv6, which is the same as bytes of the form kept
/// here).
fn cmp(a: &In6, b: &In6) -> core::cmp::Ordering {
    a.cmp(b)
}

/// The bytes a family's address occupies in the form kept here.
fn same(af: Af, a: &In6, b: &In6) -> bool {
    match af {
        Af::Inet => v4_of(a) == v4_of(b),
        Af::Inet6 => a == b,
    }
}

impl JailNet {
    /// The policy of a new prison below `parent`, with every family
    /// unrestricted until a setting says otherwise.
    #[must_use]
    pub fn new(parent: Option<Arc<JailNet>>, own_vnet: bool) -> Arc<Self> {
        Arc::new(Self {
            parent,
            own_vnet,
            st: PreemptLock::new(State {
                v4: Fam {
                    saddrsel: true,
                    ..Fam::default()
                },
                v6: Fam {
                    saddrsel: true,
                    ..Fam::default()
                },
            }),
        })
    }

    #[must_use]
    pub fn owns_vnet(&self) -> bool {
        self.own_vnet
    }

    /// `PR_IPn`: the family is restricted or disabled.
    #[must_use]
    pub fn restricted(&self, af: Af) -> bool {
        self.st.lock().fam(af).restricted
    }

    /// `PR_IPn_USER`.
    #[must_use]
    pub fn user(&self, af: Af) -> bool {
        self.st.lock().fam(af).user
    }

    /// `PR_IPn_SADDRSEL`.
    #[must_use]
    pub fn saddrsel(&self, af: Af) -> bool {
        self.st.lock().fam(af).saddrsel
    }

    pub fn set_saddrsel(&self, af: Af, on: bool) {
        self.st.lock().fam_mut(af).saddrsel = on;
    }

    /// The addresses, primary first, as `jail_get` gives them.
    #[must_use]
    pub fn addrs(&self, af: Af) -> Vec<In6> {
        self.st.lock().fam(af).list.clone().unwrap_or_default()
    }

    /// A new jail that was given no `ip4` or `ip6` parameter: restricted,
    /// with no addresses, the family disabled (`PR_IPn | PR_IPn_USER`).
    pub fn set_disabled(&self, af: Af) {
        let mut st = self.st.lock();
        let f = st.fam_mut(af);
        f.user = true;
        f.restricted = true;
        f.list = None;
    }

    /// A new jail whose family the user left to inherit: the parent's
    /// restriction and a copy of its list (`prison_ip_dup`).
    pub fn inherit(&self, af: Af) {
        let Some(parent) = &self.parent else {
            return;
        };
        let (restricted, list) = {
            let p = parent.st.lock();
            (p.fam(af).restricted, p.fam(af).list.clone())
        };
        let mut st = self.st.lock();
        let f = st.fam_mut(af);
        f.restricted = restricted;
        if list.is_some() {
            f.list = list;
        }
    }

    /// Restricts the family to `list` (`PR_IPn_USER`, `prison_ip_set`):
    /// `jail_set`'s `ip4.addr` or `ip6.addr`, after [`parse`].
    pub fn set_list(&self, af: Af, list: Option<Vec<In6>>) {
        let mut st = self.st.lock();
        let f = st.fam_mut(af);
        f.user = true;
        f.restricted = true;
        f.list = list;
    }

    /// `prison_ip_restrict`: after a parent's list changed, a descendant
    /// that inherits keeps the parent's list, and one with a list of its
    /// own keeps the addresses the parent still has.
    pub fn restrict(&self, af: Af) {
        let Some(parent) = &self.parent else {
            return;
        };
        let (pflag, plist) = {
            let p = parent.st.lock();
            (p.fam(af).restricted, p.fam(af).list.clone())
        };
        let mut st = self.st.lock();
        let f = st.fam_mut(af);
        let _ = pflag;
        let Some(plist) = plist else {
            // The parent has no list: nothing below it has one either.
            f.list = None;
            return;
        };
        if !f.restricted {
            // No settings of its own: the parent's list (the flag stays as it was).
            f.list = Some(plist);
            return;
        }
        if let Some(mine) = &f.list {
            let kept: Vec<In6> = mine
                .iter()
                .filter(|a| plist.iter().any(|b| same(af, a, b)))
                .copied()
                .collect();
            f.list = (!kept.is_empty()).then_some(kept);
        }
    }

    /// Whether `list` is within this prison's own list (`prison_ip_parent_match`),
    /// for a child that asks for `list`.
    #[must_use]
    pub fn list_contains_all(&self, af: Af, list: &[In6]) -> bool {
        let st = self.st.lock();
        let Some(mine) = &st.fam(af).list else {
            return false;
        };
        let Some(first) = list.first() else {
            return true;
        };
        if !mine.iter().any(|b| same(af, first, b)) {
            return false;
        }
        list.iter()
            .skip(1)
            .all(|a| same(af, a, &mine[0]) || mine.iter().skip(1).any(|b| same(af, a, b)))
    }

    /// Whether the prison's list has `a` (`prison_ip_check` without the
    /// restriction flag): `EAFNOSUPPORT` if it has no list.
    fn in_list(st: &State, af: Af, a: &In6) -> Result<(), Errno> {
        let f = st.fam(af);
        let Some(list) = &f.list else {
            return Err(Errno::EAFNOSUPPORT);
        };
        if list.first().is_some_and(|p| same(af, p, a)) {
            return Ok(());
        }
        if list
            .iter()
            .skip(1)
            .any(|b| cmp(&norm(af, b), &norm(af, a)).is_eq())
        {
            Ok(())
        } else {
            Err(Errno::EADDRNOTAVAIL)
        }
    }

    /// `prison_check_ipN`: whether the jail may use `a`.
    pub fn check(&self, af: Af, a: &In6) -> Result<(), Errno> {
        let st = self.st.lock();
        if !st.fam(af).restricted {
            return Ok(());
        }
        Self::in_list(&st, af, a)
    }

    /// `prison_check_ipN_locked` on the quiet path: no error means "use it".
    #[must_use]
    pub fn allows(&self, af: Af, a: &In6) -> bool {
        self.check(af, a).is_ok()
    }

    /// `prison_local_ipN`: the address a bind of `a` is for. A wildcard bind
    /// of a one-address jail is that address (for IPv6 only when the socket
    /// is `v6only`); loopback is the primary address.
    pub fn local(&self, af: Af, a: &mut In6, v6only: bool) -> Result<(), Errno> {
        let st = self.st.lock();
        let f = st.fam(af);
        if !f.restricted {
            return Ok(());
        }
        let Some(list) = &f.list else {
            return Err(Errno::EAFNOSUPPORT);
        };
        let any = match af {
            Af::Inet => v4_of(a) == [0; 4],
            Af::Inet6 => is_unspecified(a),
        };
        if any {
            let alone = list.len() == 1;
            if alone && (af == Af::Inet || v6only) {
                *a = list[0];
            }
            return Ok(());
        }
        match Self::in_list(&st, af, a) {
            Err(Errno::EADDRNOTAVAIL) if is_loopback(af, a) => {
                *a = list[0];
                Ok(())
            }
            r => r,
        }
    }

    /// `prison_remote_ipN`: a connect to loopback goes to the primary
    /// address, if the jail does not own loopback.
    pub fn remote(&self, af: Af, a: &mut In6) -> Result<(), Errno> {
        let st = self.st.lock();
        let f = st.fam(af);
        if !f.restricted {
            return Ok(());
        }
        let Some(list) = &f.list else {
            return Err(Errno::EAFNOSUPPORT);
        };
        if is_loopback(af, a) && Self::in_list(&st, af, a) == Err(Errno::EADDRNOTAVAIL) {
            *a = list[0];
        }
        Ok(())
    }

    /// `prison_get_ipN`: the primary address, if the jail is restricted
    /// (`Ok(None)` if it is not).
    pub fn primary(&self, af: Af) -> Result<Option<In6>, Errno> {
        let st = self.st.lock();
        let f = st.fam(af);
        if !f.restricted {
            return Ok(None);
        }
        match &f.list {
            Some(l) => Ok(l.first().copied()),
            None => Err(Errno::EAFNOSUPPORT),
        }
    }

    /// `prison_saddrsel_ipN`: the primary address a source address must be
    /// when the jail does not select one; `None` when selection is free.
    #[must_use]
    pub fn forced_source(&self, af: Af) -> Option<In6> {
        let st = self.st.lock();
        let f = st.fam(af);
        if f.saddrsel {
            return None;
        }
        // `prison_get_ipN` failing, or an unspecified primary, leaves it free.
        if !f.restricted {
            return None;
        }
        let p = f.list.as_ref()?.first().copied()?;
        let any = match af {
            Af::Inet => v4_of(&p) == [0; 4],
            Af::Inet6 => is_unspecified(&p),
        };
        (!any).then_some(p)
    }

    /// `prison_check_af`: whether sockets of the family may be made.
    pub fn check_af(&self, af: Af) -> Result<(), Errno> {
        if self.own_vnet {
            return Ok(());
        }
        let st = self.st.lock();
        let f = st.fam(af);
        if f.restricted && f.list.is_none() {
            Err(Errno::EAFNOSUPPORT)
        } else {
            Ok(())
        }
    }

    /// The prison whose list governs this one (`prison_equal_ipN`): up the
    /// tree to the first with a vnet of its own or a user setting.
    fn governing(self: &Arc<Self>, af: Af) -> *const JailNet {
        let mut p = self;
        loop {
            let up = match &p.parent {
                Some(up) if !p.own_vnet && !p.st.lock().fam(af).user => up,
                _ => return Arc::as_ptr(p),
            };
            p = up;
        }
    }

    /// `prison_equal_ipN`: whether two prisons share one address policy
    /// (for the bind conflict and lookups: a jail's socket does not clash
    /// with a socket of a jail with other addresses).
    #[must_use]
    pub fn equal(a: &Option<Arc<JailNet>>, b: &Option<Arc<JailNet>>, af: Af) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(x), Some(y)) if Arc::ptr_eq(x, y) => true,
            _ => {
                let end = |j: &Option<Arc<JailNet>>| j.as_ref().map(|j| j.governing(af));
                end(a) == end(b)
            }
        }
    }
}

/// An address in the form compared (IPv4 as its four bytes).
fn norm(af: Af, a: &In6) -> In6 {
    match af {
        Af::Inet => net::addr::from_v4(v4_of(a)),
        Af::Inet6 => *a,
    }
}

fn is_loopback(af: Af, a: &In6) -> bool {
    match af {
        Af::Inet => v4_of(a) == [127, 0, 0, 1],
        Af::Inet6 => *a == LOOPBACK6,
    }
}

/// `prison_ip_copyin`: `bytes` as a list of `af` addresses, the primary
/// kept first and the rest sorted; `None` for an invalid list (a broadcast
/// or unspecified address, a duplicate, a length that is not a multiple).
#[must_use]
pub fn parse(af: Af, bytes: &[u8]) -> Option<Vec<In6>> {
    let size = match af {
        Af::Inet => 4,
        Af::Inet6 => 16,
    };
    if bytes.is_empty() || !bytes.len().is_multiple_of(size) {
        return None;
    }
    let mut v: Vec<In6> = bytes
        .chunks_exact(size)
        .map(|c| {
            let mut a = [0u8; 16];
            match af {
                Af::Inet => a[12..].copy_from_slice(c),
                Af::Inet6 => a.copy_from_slice(c),
            }
            a
        })
        .collect();
    if v.len() > 1 {
        v[1..].sort_by(cmp);
    }
    for i in 0..v.len() {
        let bad = match af {
            Af::Inet => net::addr::is_broadcast4(&v4_of(&v[i])),
            Af::Inet6 => is_unspecified(&v[i]),
        };
        if bad {
            return None;
        }
        if i + 1 < v.len() && (cmp(&v[0], &v[i + 1]).is_eq() || cmp(&v[i], &v[i + 1]).is_eq()) {
            return None;
        }
    }
    Some(v)
}

/// A list's bytes as `jail_get` returns them.
#[must_use]
pub fn unparse(af: Af, list: &[In6]) -> Vec<u8> {
    let mut out = Vec::new();
    for a in list {
        match af {
            Af::Inet => out.extend_from_slice(&v4_of(a)),
            Af::Inet6 => out.extend_from_slice(a),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use net::addr::from_v4;

    fn ip4(a: u8, b: u8, c: u8, d: u8) -> In6 {
        from_v4([a, b, c, d])
    }

    fn jail(addrs: &[In6]) -> Arc<JailNet> {
        let j = JailNet::new(None, false);
        j.set_list(Af::Inet, Some(addrs.to_vec()));
        j
    }

    #[test]
    fn an_unrestricted_jail_allows_everything() {
        let j = JailNet::new(None, false);
        let mut a = ip4(0, 0, 0, 0);
        assert!(j.check(Af::Inet, &ip4(10, 1, 1, 1)).is_ok());
        assert!(j.local(Af::Inet, &mut a, false).is_ok());
        assert_eq!(a, ip4(0, 0, 0, 0));
        assert!(j.check_af(Af::Inet).is_ok());
    }

    #[test]
    fn a_new_jail_with_no_addresses_has_no_family() {
        let j = JailNet::new(None, false);
        j.set_disabled(Af::Inet);
        assert_eq!(j.check_af(Af::Inet), Err(Errno::EAFNOSUPPORT));
        assert_eq!(
            j.check(Af::Inet, &ip4(10, 1, 1, 1)),
            Err(Errno::EAFNOSUPPORT)
        );
        assert!(j.check_af(Af::Inet6).is_ok());
    }

    #[test]
    fn parse_keeps_the_primary_and_sorts_the_rest() {
        let l = parse(Af::Inet, &[10, 0, 0, 9, 10, 0, 0, 5, 10, 0, 0, 2]).unwrap();
        assert_eq!(l, [ip4(10, 0, 0, 9), ip4(10, 0, 0, 2), ip4(10, 0, 0, 5)]);
        assert!(parse(Af::Inet, &[10, 0, 0, 1, 10, 0, 0, 1]).is_none());
        assert!(parse(Af::Inet, &[255, 255, 255, 255]).is_none());
        assert!(parse(Af::Inet, &[1, 2, 3]).is_none());
        assert!(parse(Af::Inet6, &[0; 16]).is_none());
    }

    #[test]
    fn check_finds_the_primary_and_the_rest() {
        let j = jail(&parse(Af::Inet, &[10, 0, 0, 9, 10, 0, 0, 5, 10, 0, 0, 2]).unwrap());
        assert!(j.check(Af::Inet, &ip4(10, 0, 0, 9)).is_ok());
        assert!(j.check(Af::Inet, &ip4(10, 0, 0, 5)).is_ok());
        assert_eq!(
            j.check(Af::Inet, &ip4(10, 0, 0, 3)),
            Err(Errno::EADDRNOTAVAIL)
        );
    }

    #[test]
    fn local_maps_the_wildcard_and_loopback() {
        let one = jail(&[ip4(10, 0, 0, 9)]);
        let mut a = ip4(0, 0, 0, 0);
        one.local(Af::Inet, &mut a, false).unwrap();
        assert_eq!(a, ip4(10, 0, 0, 9));
        let mut lo = ip4(127, 0, 0, 1);
        one.local(Af::Inet, &mut lo, false).unwrap();
        assert_eq!(lo, ip4(10, 0, 0, 9));
        let mut other = ip4(10, 0, 0, 3);
        assert_eq!(
            one.local(Af::Inet, &mut other, false),
            Err(Errno::EADDRNOTAVAIL)
        );
        // Two addresses: the wildcard stays.
        let two = jail(&[ip4(10, 0, 0, 9), ip4(10, 0, 0, 2)]);
        let mut a = ip4(0, 0, 0, 0);
        two.local(Af::Inet, &mut a, false).unwrap();
        assert_eq!(a, ip4(0, 0, 0, 0));
    }

    #[test]
    fn remote_sends_loopback_to_the_primary() {
        let j = jail(&[ip4(10, 0, 0, 9)]);
        let mut a = ip4(127, 0, 0, 1);
        j.remote(Af::Inet, &mut a).unwrap();
        assert_eq!(a, ip4(10, 0, 0, 9));
        let mut b = ip4(8, 8, 8, 8);
        j.remote(Af::Inet, &mut b).unwrap();
        assert_eq!(b, ip4(8, 8, 8, 8));
    }

    #[test]
    fn forced_source_follows_saddrsel() {
        let j = jail(&[ip4(10, 0, 0, 9)]);
        assert_eq!(j.forced_source(Af::Inet), None);
        j.set_saddrsel(Af::Inet, false);
        assert_eq!(j.forced_source(Af::Inet), Some(ip4(10, 0, 0, 9)));
    }

    #[test]
    fn a_child_must_stay_within_its_parents_addresses() {
        let p = jail(&[ip4(10, 0, 0, 9), ip4(10, 0, 0, 2), ip4(10, 0, 0, 5)]);
        assert!(p.list_contains_all(Af::Inet, &[ip4(10, 0, 0, 5)]));
        assert!(p.list_contains_all(Af::Inet, &[ip4(10, 0, 0, 2), ip4(10, 0, 0, 9)]));
        assert!(!p.list_contains_all(Af::Inet, &[ip4(10, 0, 0, 3)]));
        assert!(!p.list_contains_all(Af::Inet, &[ip4(10, 0, 0, 2), ip4(10, 0, 0, 3)]));
    }

    #[test]
    fn restrict_drops_what_the_parent_lost() {
        let p = jail(&[ip4(10, 0, 0, 1), ip4(10, 0, 0, 2), ip4(10, 0, 0, 3)]);
        let c = JailNet::new(Some(Arc::clone(&p)), false);
        c.set_list(Af::Inet, Some(vec![ip4(10, 0, 0, 2), ip4(10, 0, 0, 3)]));
        p.set_list(Af::Inet, Some(vec![ip4(10, 0, 0, 1), ip4(10, 0, 0, 3)]));
        c.restrict(Af::Inet);
        assert_eq!(c.addrs(Af::Inet), [ip4(10, 0, 0, 3)]);
    }

    #[test]
    fn equal_walks_up_to_the_governing_jail() {
        let p = jail(&[ip4(10, 0, 0, 1)]);
        let inherits = JailNet::new(Some(Arc::clone(&p)), false);
        let own = JailNet::new(Some(Arc::clone(&p)), false);
        own.set_list(Af::Inet, Some(vec![ip4(10, 0, 0, 1)]));
        let (p, i, o) = (Some(p), Some(inherits), Some(own));
        assert!(JailNet::equal(&p, &i, Af::Inet));
        assert!(!JailNet::equal(&p, &o, Af::Inet));
        assert!(!JailNet::equal(&p, &None, Af::Inet));
    }
}
