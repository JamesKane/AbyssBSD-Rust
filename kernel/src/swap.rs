// SPDX-License-Identifier: BSD-2-Clause
//! Swap space: the devices anonymous pages go to when memory is short, the
//! slots on them, and `swapon(2)`.
//!
//! A device is a disk or partition (a GPT `freebsd-swap` partition) that
//! the caller names; it is claimed so no file system mounts it. Its pages
//! are numbered after the devices before it, so a slot is one number
//! system-wide, as FreeBSD's swap blocks are within `swblk`s. Each device
//! keeps a bitmap of its free pages (FreeBSD's `blist`). The page daemon
//! allocates a slot, writes the page to it, and the object records the
//! slot in place of the page ([`vm::object::SwapSpace`]).
//!
//! Behavior reference: sys/vm/swap_pager.c (`swaponsomething`,
//! `swp_pager_getswapspace`, `sysctl_vm_swap_info`).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::errno::Errno;
use sched::Sleepable;
use sync::SpinLock;
use vm::object::{FreshPages, PagerError, SwapSpace};

const PAGE: u64 = 4096;
const PAGE_USIZE: usize = 4096;

/// One swap device.
struct Device {
    disk: Arc<storage::Disk>,
    /// Keeps the disk from being mounted.
    _claim: storage::disk::MountClaim,
    name: String,
    /// Its first slot.
    base: u64,
    pages: u64,
    used: u64,
    /// One bit per page, set when taken.
    bitmap: Vec<u64>,
    /// Where the last allocation ended.
    hint: usize,
    /// Being taken away (`swapoff`): nothing new goes on it.
    closing: bool,
}

impl Device {
    fn take(&mut self) -> Option<u64> {
        if self.closing {
            return None;
        }
        let words = self.bitmap.len();
        for k in 0..words {
            let w = (self.hint + k) % words;
            let word = self.bitmap[w];
            if word != u64::MAX {
                let bit = u64::from(word.trailing_ones());
                let page = w as u64 * 64 + bit;
                if page >= self.pages {
                    continue;
                }
                self.bitmap[w] |= 1 << bit;
                self.used += 1;
                self.hint = w;
                return Some(self.base + page);
            }
        }
        None
    }

    /// `n` free pages in a row, taken.
    fn take_run(&mut self, n: u64) -> Option<u64> {
        if self.closing {
            return None;
        }
        let start = (self.hint as u64 * 64).min(self.pages);
        let mut run = 0;
        let mut first = 0;
        for k in 0..self.pages {
            let page = (start + k) % self.pages;
            if page == 0 {
                run = 0;
            }
            let taken =
                self.bitmap[usize::try_from(page / 64).unwrap_or(0)] & (1 << (page % 64)) != 0;
            if taken {
                run = 0;
                continue;
            }
            if run == 0 {
                first = page;
            }
            run += 1;
            if run == n {
                for p in first..first + n {
                    self.bitmap[usize::try_from(p / 64).unwrap_or(0)] |= 1 << (p % 64);
                }
                self.used += n;
                self.hint = usize::try_from((first + n) / 64).unwrap_or(0) % self.bitmap.len();
                return Some(self.base + first);
            }
        }
        None
    }

    fn give(&mut self, slot: u64) {
        let page = slot - self.base;
        let (w, bit) = (usize::try_from(page / 64).unwrap_or(0), page % 64);
        if self.bitmap[w] & (1 << bit) != 0 {
            self.bitmap[w] &= !(1 << bit);
            self.used -= 1;
            self.hint = w;
        }
    }
}

struct Table {
    devices: Vec<Device>,
    /// The first slot of the next device.
    next_base: u64,
}

static TABLE: SpinLock<Table> = SpinLock::new(Table {
    devices: Vec::new(),
    next_base: 0,
});

/// The swap space the VM system pages anonymous memory to.
struct Space;

static SPACE: Space = Space;

/// Makes swap known to the VM system (no device yet).
pub(crate) fn init() {
    vm::object::set_swap_space(&SPACE);
}

/// The disk and byte offset of `slot`.
fn locate(slot: u64) -> Option<(Arc<storage::Disk>, u64)> {
    locate_run(slot).map(|(disk, offset, _)| (disk, offset))
}

/// As [`locate`], with how many slots from `slot` on are on that disk.
fn locate_run(slot: u64) -> Option<(Arc<storage::Disk>, u64, u64)> {
    let t = TABLE.lock();
    let d = t
        .devices
        .iter()
        .find(|d| slot >= d.base && slot < d.base + d.pages)?;
    let at = slot - d.base;
    Some((Arc::clone(&d.disk), at * PAGE, d.pages - at))
}

impl SwapSpace for Space {
    fn alloc(&self) -> Option<u64> {
        let mut t = TABLE.lock();
        t.devices.iter_mut().find_map(Device::take)
    }

    fn alloc_run(&self, n: usize) -> Option<u64> {
        let n = n as u64;
        let mut t = TABLE.lock();
        t.devices.iter_mut().find_map(|d| d.take_run(n))
    }

    fn free(&self, slot: u64) {
        let mut t = TABLE.lock();
        if let Some(d) = t
            .devices
            .iter_mut()
            .find(|d| slot >= d.base && slot < d.base + d.pages)
        {
            d.give(slot);
        }
    }

    fn may_keep(&self, slot: u64) -> bool {
        TABLE
            .lock()
            .devices
            .iter()
            .any(|d| !d.closing && slot >= d.base && slot < d.base + d.pages)
    }

    fn write(&self, slot: u64, page: &[u8]) -> Result<(), PagerError> {
        let (disk, offset) = locate(slot).ok_or(PagerError)?;
        // SAFETY: called by the page daemon, a thread that may sleep.
        let s = unsafe { Sleepable::assume() };
        disk.write(&s, offset, page).map_err(|_| PagerError)
    }

    fn read(&self, slot: u64, page: &mut [u8]) -> Result<(), PagerError> {
        let (disk, offset) = locate(slot).ok_or(PagerError)?;
        // SAFETY: called from a fault, a page lookup, or `swapoff`, in
        // thread context with no lock held that a sleep may not hold
        // (`Object::swap_in`).
        let s = unsafe { Sleepable::assume() };
        let bytes = disk.read(&s, offset, page.len()).map_err(|_| PagerError)?;
        page.copy_from_slice(&bytes);
        Ok(())
    }

    fn read_pages(&self, slot: u64, pages: &Arc<FreshPages>) -> Option<Result<(), PagerError>> {
        // SAFETY: as `read`.
        let s = unsafe { Sleepable::assume() };
        let n = pages.len() / PAGE_USIZE;
        let mut done = 0;
        while done < n {
            // Two devices' slots follow one another: a transfer each.
            let Some((disk, offset, left)) = locate_run(slot + done as u64) else {
                return Some(Err(PagerError));
            };
            let here = (n - done).min(usize::try_from(left).unwrap_or(usize::MAX));
            let into = pages.slice(done * PAGE_USIZE, here * PAGE_USIZE);
            let reads = disk.start_reads_into(&s, alloc::vec![(offset, into)]);
            if disk.finish_reads_into(&s, reads).is_err() {
                return Some(Err(PagerError));
            }
            done += here;
        }
        Some(Ok(()))
    }
}

/// `swapon(2)`: adds the disk or partition `path` names (`/dev/gpt/swap0`,
/// `/dev/ada0p3`) to the swap space.
pub(crate) fn swapon(path: &str) -> Result<(), Errno> {
    let name = path.strip_prefix("/dev/").ok_or(Errno::ENOENT)?;
    let disk = storage::disk::find(name).ok_or(Errno::ENOENT)?;
    let claim = disk.claim_for_mount().ok_or(Errno::EBUSY)?;
    let pages = disk.bytes() / PAGE;
    if pages == 0 {
        // `swaponsomething`: "swap device too small".
        return Err(Errno::EINVAL);
    }
    let words = usize::try_from(pages.div_ceil(64)).map_err(|_| Errno::ENOMEM)?;
    let mut bitmap = Vec::new();
    bitmap.try_reserve_exact(words).map_err(|_| Errno::ENOMEM)?;
    bitmap.resize(words, 0);
    let mut t = TABLE.lock();
    if t.devices.iter().any(|d| d.name == name) {
        return Err(Errno::EBUSY);
    }
    let base = t.next_base;
    t.next_base += pages;
    t.devices.push(Device {
        disk,
        _claim: claim,
        name: String::from(name),
        base,
        pages,
        used: 0,
        bitmap,
        hint: 0,
        closing: false,
    });
    Ok(())
}

/// `swapoff(2)`: reads back what is on the device `path` names and removes
/// it. `ENOMEM` if it cannot all be read back (no memory for it).
pub(crate) fn swapoff(path: &str) -> Result<(), Errno> {
    let name = path.strip_prefix("/dev/").ok_or(Errno::ENOENT)?;
    let (base, pages) = {
        let mut t = TABLE.lock();
        let d = t
            .devices
            .iter_mut()
            .find(|d| d.name == name)
            .ok_or(Errno::EINVAL)?;
        // What is already out of the device must fit elsewhere, in memory
        // or on other devices (`swap_pager_swapoff`'s check).
        d.closing = true;
        (d.base, d.pages)
    };
    if vm::object::swap_in_range(base, base + pages).is_err() {
        if let Some(d) = TABLE.lock().devices.iter_mut().find(|d| d.name == name) {
            d.closing = false;
        }
        return Err(Errno::ENOMEM);
    }
    let mut t = TABLE.lock();
    if let Some(i) = t.devices.iter().position(|d| d.name == name) {
        if t.devices[i].used != 0 {
            // A write that was under way when it was closed.
            t.devices[i].closing = false;
            return Err(Errno::EBUSY);
        }
        t.devices.remove(i);
    }
    Ok(())
}

/// Pages of swap in all, and in use.
pub(crate) fn totals() -> (u64, u64) {
    let t = TABLE.lock();
    t.devices
        .iter()
        .fold((0, 0), |(p, u), d| (p + d.pages, u + d.used))
}

/// Whether a slot can be had: one is free on a device that is staying.
pub(crate) fn has_room() -> bool {
    TABLE
        .lock()
        .devices
        .iter()
        .any(|d| !d.closing && d.used < d.pages)
}

/// How many swap devices there are.
pub(crate) fn devices() -> usize {
    TABLE.lock().devices.len()
}

/// Each device's name, size and use, in pages.
pub(crate) fn info() -> Vec<(String, u64, u64)> {
    TABLE
        .lock()
        .devices
        .iter()
        .map(|d| (d.name.clone(), d.pages, d.used))
        .collect()
}
