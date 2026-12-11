// SPDX-License-Identifier: BSD-2-Clause
//! The sound devices that exist (`devclass_find("pcm")`), for `sndstat`, `SNDCTL_SYSINFO`, and the
//! default unit (`hw.snd.default_unit`).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, Ordering};

use sync::SpinLock;

use crate::pcm::Pcm;

static DEVICES: SpinLock<Vec<Arc<Pcm>>> = SpinLock::new(Vec::new());
static DEFAULT_UNIT: AtomicI32 = AtomicI32::new(0);

/// Adds a device, in unit order.
pub fn add(p: Arc<Pcm>) {
    let mut d = DEVICES.lock();
    d.push(p);
    d.sort_by_key(|p| p.config().unit);
}

/// Takes a device away.
pub fn remove(p: &Arc<Pcm>) {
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
    DEVICES.lock().iter().find(|p| p.config().unit == unit).cloned()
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
    Ok(())
}
