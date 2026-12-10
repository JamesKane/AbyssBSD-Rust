// SPDX-License-Identifier: BSD-2-Clause
//! What each real user holds, for the per-user limits (FreeBSD's
//! `struct uidinfo`): kqueues (`RLIMIT_KQUEUES`) and pseudo-terminals
//! (`RLIMIT_NPTS`). A [`Charge`] counts one against its user while it
//! lives.
//!
//! Behavior reference: sys/kern/kern_resource.c (`chgkqcnt`,
//! `chgptscnt`).

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use abi::errno::Errno;
use abi::resource::{RLIM_INFINITY, rlimit};
use sync::SpinLock;

/// What is counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Kqueues,
    Ptys,
}

impl Kind {
    const fn limit(self) -> u32 {
        match self {
            Self::Kqueues => rlimit::KQUEUES,
            Self::Ptys => rlimit::NPTS,
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

static COUNTS: SpinLock<BTreeMap<u32, [u64; 2]>> = SpinLock::new(BTreeMap::new());

/// How many `kind` real user `ruid` holds (`ui_kqcnt`, `ui_ptscnt`).
pub(crate) fn count(ruid: u32, kind: Kind) -> u64 {
    COUNTS.lock().get(&ruid).map_or(0, |n| n[kind.index()])
}

/// One `kind` counted against real user `ruid`.
#[derive(Debug)]
pub(crate) struct Charge {
    ruid: u32,
    kind: Kind,
}

impl Charge {
    /// Counts one `kind` against the calling process's real user, held to
    /// its soft limit: `fail` if that is reached (FreeBSD's `chg*cnt`
    /// failing, which each caller turns into its own error).
    pub(crate) fn take(kind: Kind, fail: Errno) -> Result<Self, Errno> {
        let (ruid, max) = crate::proc::Process::with_current(|p| {
            (
                p.cred().ruid,
                p.limits.lock()[kind.limit() as usize].rlim_cur,
            )
        })
        .unwrap_or((0, RLIM_INFINITY));
        let mut c = COUNTS.lock();
        let n = &mut c.entry(ruid).or_default()[kind.index()];
        if max != RLIM_INFINITY && *n + 1 > max {
            return Err(fail);
        }
        *n += 1;
        Ok(Self { ruid, kind })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut c = COUNTS.lock();
        if let Some(n) = c.get_mut(&self.ruid) {
            n[self.kind.index()] -= 1;
            if n.iter().all(|&v| v == 0) {
                c.remove(&self.ruid);
            }
        }
    }
}

/// `vm.overcommit`'s bits (`SWAP_RESERVE_*`).
pub(crate) mod overcommit {
    /// Refuse a reservation past the swap (and, with `ALLOW_NONWIRED`, the memory).
    pub(crate) const FORCE_ON: i32 = 1;
    /// Hold each user to `RLIMIT_SWAP`.
    pub(crate) const RLIMIT_ON: i32 = 2;
    /// Count the memory that is not wired as room for reservations.
    pub(crate) const ALLOW_NONWIRED: i32 = 4;
}

/// `vm.overcommit`.
pub(crate) static OVERCOMMIT: AtomicI32 = AtomicI32::new(0);

/// `swap_reserved`, in pages: what every private writable mapping may need on swap.
pub(crate) static SWAP_RESERVED: AtomicU64 = AtomicU64::new(0);

/// What a real user has reserved (`ui_vmsize`, in pages).
#[derive(Debug)]
pub(crate) struct UserVm {
    ruid: u32,
    vmsize: AtomicU64,
}

static USERS: SpinLock<BTreeMap<u32, Arc<UserVm>>> = SpinLock::new(BTreeMap::new());

/// The reservations of real user `ruid`.
pub(crate) fn user_vm(ruid: u32) -> Arc<UserVm> {
    let mut u = USERS.lock();
    Arc::clone(u.entry(ruid).or_insert_with(|| {
        Arc::new(UserVm {
            ruid,
            vmsize: AtomicU64::new(0),
        })
    }))
}

impl UserVm {
    pub(crate) const fn ruid(&self) -> u32 {
        self.ruid
    }

    /// Pages reserved (`ui_vmsize`).
    pub(crate) fn pages(&self) -> u64 {
        self.vmsize.load(Ordering::Relaxed)
    }
}

/// `RLIMIT_SWAP` usage of `ruid`, as `getrlimitusage` gives it: pages (FreeBSD 15.1 keeps
/// `ui_vmsize` in pages and compares the limit, in bytes, with it unconverted).
pub(crate) fn vmsize(ruid: u32) -> u64 {
    USERS.lock().get(&ruid).map_or(0, |u| u.pages())
}

impl vm::map::Account for UserVm {
    /// `swap_reserve_by_cred`.
    fn reserve(&self, pages: u64) -> bool {
        use crate::cred::Priv;
        // Relaxed: counters; the checks tolerate a race by a few pages, as FreeBSD's do.
        let prev = SWAP_RESERVED.fetch_add(pages, Ordering::Relaxed);
        let r = prev + pages;
        let oc = OVERCOMMIT.load(Ordering::Relaxed);
        let mut limit = crate::swap::totals().0;
        if r > limit && oc & overcommit::ALLOW_NONWIRED != 0 {
            let (all, _, _) = crate::vmmeter::pages();
            let t = crate::mm::thresholds();
            limit += all
                .saturating_sub(t.free_reserved)
                .saturating_sub(crate::vmmeter::wired());
        }
        if oc & overcommit::FORCE_ON != 0
            && r > limit
            && crate::fs::priv_check(Priv::VmSwapNoquota).is_err()
        {
            SWAP_RESERVED.fetch_sub(pages, Ordering::Relaxed);
            return false;
        }
        let before = self.vmsize.fetch_add(pages, Ordering::Relaxed);
        if oc & overcommit::RLIMIT_ON != 0 {
            let max = crate::proc::Process::with_current(|p| {
                p.limits.lock()[rlimit::SWAP as usize].rlim_cur
            })
            .unwrap_or(RLIM_INFINITY);
            if before + pages > max && crate::fs::priv_check(Priv::VmSwapNorlimit).is_err() {
                self.vmsize.fetch_sub(pages, Ordering::Relaxed);
                SWAP_RESERVED.fetch_sub(pages, Ordering::Relaxed);
                return false;
            }
        }
        true
    }

    /// `swap_release_by_cred`.
    fn release(&self, pages: u64) {
        SWAP_RESERVED.fetch_sub(pages, Ordering::Relaxed);
        self.vmsize.fetch_sub(pages, Ordering::Relaxed);
    }
}

/// Charges mappings to the calling process's real user.
pub(crate) struct VmCharger;

impl vm::map::Charger for VmCharger {
    fn current(&self) -> Option<Arc<dyn vm::map::Account>> {
        crate::proc::Process::with_current(|p| p.vm_account() as Arc<dyn vm::map::Account>)
    }
}

pub(crate) static CHARGER: VmCharger = VmCharger;
