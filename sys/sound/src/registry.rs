// SPDX-License-Identifier: BSD-2-Clause
//! The sound devices that exist (`devclass_find("pcm")`), for `sndstat`, `SNDCTL_SYSINFO`, and the
//! default unit (`hw.snd.default_unit`).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, Ordering};

use sync::SpinLock;

use sched::Sleepable;
use sync::Once;

use crate::pcm::Pcm;

/// What the kernel does when a device appears or goes: its nodes, sysctls, and events.
pub trait Observer: Send + Sync {
    fn added(&self, s: &Sleepable, p: &Arc<Pcm>);
    fn removed(&self, s: &Sleepable, p: &Arc<Pcm>);
}

static OBSERVER: Once<&'static dyn Observer> = Once::new();

/// Installs the kernel's observer, once.
pub fn set_observer(o: &'static dyn Observer) {
    let _ = OBSERVER.set(o);
}

static DEVICES: SpinLock<Vec<Arc<Pcm>>> = SpinLock::new(Vec::new());
static DEFAULT_UNIT: AtomicI32 = AtomicI32::new(0);

/// Adds a device, in unit order.
pub fn add(s: &Sleepable, p: Arc<Pcm>) {
    insert(&p);
    if let Some(o) = OBSERVER.get() {
        o.added(s, &p);
    }
    crate::native::device_added(&p);
}

/// Takes a device away.
pub fn remove(s: &Sleepable, p: &Arc<Pcm>) {
    take(p);
    crate::native::device_removed(p);
    if let Some(o) = OBSERVER.get() {
        o.removed(s, p);
    }
}

/// The list's half of [`add`].
pub(crate) fn insert(p: &Arc<Pcm>) {
    let mut d = DEVICES.lock();
    d.push(Arc::clone(p));
    d.sort_by_key(|p| p.config().unit);
}

/// The list's half of [`remove`].
pub(crate) fn take(p: &Arc<Pcm>) {
    DEVICES.lock().retain(|x| !Arc::ptr_eq(x, p));
}

/// Every device, by unit.
#[must_use]
pub fn all() -> Vec<Arc<Pcm>> {
    DEVICES.lock().clone()
}

/// The device with unit `unit`.
#[must_use]
pub fn unit(unit: u32) -> Option<Arc<Pcm>> {
    DEVICES
        .lock()
        .iter()
        .find(|p| p.config().unit == unit)
        .cloned()
}

/// `hw.snd.default_unit`.
#[must_use]
pub fn default_unit() -> i32 {
    DEFAULT_UNIT.load(Ordering::Relaxed)
}

/// Sets `hw.snd.default_unit`: `EINVAL` for a unit that does not exist.
///
/// # Errors
///
/// `EINVAL` if no device has that unit.
pub fn set_default_unit(u: i32) -> Result<(), abi::errno::Errno> {
    if u32::try_from(u).ok().and_then(unit).is_none() {
        return Err(abi::errno::Errno::EINVAL);
    }
    DEFAULT_UNIT.store(u, Ordering::Relaxed);
    crate::native::default_changed();
    Ok(())
}
