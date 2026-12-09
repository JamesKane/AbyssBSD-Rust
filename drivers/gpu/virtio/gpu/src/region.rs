// SPDX-License-Identifier: BSD-2-Clause
//! The host-visible memory region: the range of the device's memory that the
//! host maps its buffers into. Ranges are handed out first fit, a page at a
//! time, and coalesced when given back.

use alloc::vec::Vec;

use sync::SpinLock;

const PAGE: u64 = 4096;

/// The free ranges of a region, as `(offset, length)` sorted by offset.
pub(crate) struct Region {
    phys: u64,
    len: u64,
    free: SpinLock<Vec<(u64, u64)>>,
}

impl Region {
    pub(crate) fn new(phys: u64, len: u64) -> Self {
        let len = len & !(PAGE - 1);
        Self {
            phys,
            len,
            free: SpinLock::new(if len == 0 {
                Vec::new()
            } else {
                alloc::vec![(0, len)]
            }),
        }
    }

    /// The region's size.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Where `offset` is, as the processor addresses it.
    pub(crate) fn phys(&self, offset: u64) -> u64 {
        self.phys + offset
    }

    /// A range of at least `size` bytes: its offset.
    pub(crate) fn alloc(&self, size: u64) -> Option<u64> {
        let size = size.checked_next_multiple_of(PAGE)?;
        if size == 0 {
            return None;
        }
        let mut free = self.free.lock();
        let i = free.iter().position(|&(_, l)| l >= size)?;
        let (off, l) = free[i];
        if l == size {
            free.remove(i);
        } else {
            free[i] = (off + size, l - size);
        }
        Some(off)
    }

    /// Gives back what [`Region::alloc`] made for `size`.
    pub(crate) fn release(&self, offset: u64, size: u64) {
        let Some(size) = size.checked_next_multiple_of(PAGE) else {
            return;
        };
        let mut free = self.free.lock();
        let i = free.partition_point(|&(o, _)| o < offset);
        free.insert(i, (offset, size));
        // Joins the range after, then the one before.
        if i + 1 < free.len() && free[i].0 + free[i].1 == free[i + 1].0 {
            free[i].1 += free[i + 1].1;
            free.remove(i + 1);
        }
        if i > 0 && free[i - 1].0 + free[i - 1].1 == free[i].0 {
            free[i - 1].1 += free[i].1;
            free.remove(i);
        }
    }

    /// How much is free.
    #[cfg(test)]
    pub(crate) fn free_bytes(&self) -> u64 {
        self.free.lock().iter().map(|r| r.1).sum()
    }
}
