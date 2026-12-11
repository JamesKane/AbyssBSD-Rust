// SPDX-License-Identifier: BSD-2-Clause
//! A channel's buffer: the bytes between a program and the device, in the program's format.
//!
//! The storage is a [`Memory`] so that the kernel can back it with pages a program maps (the
//! `mmap` of a channel buffer, docs/AUDIO.md §5.1); the host tests use [`VecMemory`].

use alloc::sync::Arc;
use alloc::vec::Vec;

use sync::SpinLock;

/// Bytes a ring and, perhaps, a program share.
pub trait Memory: Send + Sync {
    /// The size in bytes.
    fn len(&self) -> usize;
    /// The physical address of byte 0 when the memory is one run of physical pages (what a
    /// program maps), else `None`.
    fn physical(&self) -> Option<u64> {
        None
    }
    /// Whether it has no bytes.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Copies `out.len()` bytes from `offset` (inside [`Memory::len`]).
    fn read_at(&self, offset: usize, out: &mut [u8]);
    /// Copies `data` to `offset` (inside [`Memory::len`]).
    fn write_at(&self, offset: usize, data: &[u8]);
    /// Zeroes `len` bytes from `offset`.
    fn zero(&self, offset: usize, len: usize) {
        let zeros = [0u8; 256];
        let mut at = offset;
        let end = offset + len;
        while at < end {
            let n = (end - at).min(zeros.len());
            self.write_at(at, &zeros[..n]);
            at += n;
        }
    }
}

/// [`Memory`] in the heap.
pub struct VecMemory(SpinLock<Vec<u8>>);

impl VecMemory {
    /// `len` zero bytes.
    #[must_use]
    pub fn new(len: usize) -> Arc<Self> {
        Arc::new(Self(SpinLock::new(alloc::vec![0; len])))
    }
}

impl Memory for VecMemory {
    fn len(&self) -> usize {
        self.0.lock().len()
    }
    fn read_at(&self, offset: usize, out: &mut [u8]) {
        out.copy_from_slice(&self.0.lock()[offset..offset + out.len()]);
    }
    fn write_at(&self, offset: usize, data: &[u8]) {
        self.0.lock()[offset..offset + data.len()].copy_from_slice(data);
    }
}

opaque_debug!(Ring, VecMemory);

/// A circular buffer over the first `size` bytes of its memory.
pub struct Ring {
    mem: Arc<dyn Memory>,
    /// Bytes the ring uses (at most the memory's).
    size: usize,
    /// Where the next byte is read.
    head: usize,
    /// Bytes waiting.
    used: usize,
    /// Bytes ever written and ever read.
    written: u64,
    read: u64,
}

impl Ring {
    /// A ring of `size` bytes in `mem`.
    #[must_use]
    pub fn new(mem: Arc<dyn Memory>, size: usize) -> Self {
        let size = size.min(mem.len());
        Self {
            mem,
            size,
            head: 0,
            used: 0,
            written: 0,
            read: 0,
        }
    }

    /// The memory behind the ring.
    #[must_use]
    pub fn memory(&self) -> &Arc<dyn Memory> {
        &self.mem
    }

    /// The ring's size.
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Changes the size; the contents are dropped.
    pub fn resize(&mut self, size: usize) {
        self.size = size.min(self.mem.len());
        self.clear();
    }

    /// Bytes waiting.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used
    }

    /// Bytes that fit.
    #[must_use]
    pub fn free(&self) -> usize {
        self.size - self.used
    }

    /// Where the next byte is read.
    #[must_use]
    pub fn head(&self) -> usize {
        self.head
    }

    /// Bytes ever written.
    #[must_use]
    pub fn total_written(&self) -> u64 {
        self.written
    }

    /// Bytes ever read.
    #[must_use]
    pub fn total_read(&self) -> u64 {
        self.read
    }

    /// Empties it and zeroes the memory.
    pub fn clear(&mut self) {
        self.head = 0;
        self.used = 0;
        self.mem.zero(0, self.size);
    }

    /// Appends as many bytes of `data` as fit; returns how many.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.free());
        if n == 0 {
            return 0;
        }
        let tail = (self.head + self.used) % self.size;
        let first = n.min(self.size - tail);
        self.mem.write_at(tail, &data[..first]);
        if first < n {
            self.mem.write_at(0, &data[first..n]);
        }
        self.used += n;
        self.written += n as u64;
        n
    }

    /// Copies up to `out.len()` waiting bytes into `out` without taking them.
    pub fn peek(&self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.used);
        if n == 0 {
            return 0;
        }
        let first = n.min(self.size - self.head);
        self.mem.read_at(self.head, &mut out[..first]);
        if first < n {
            self.mem.read_at(0, &mut out[first..n]);
        }
        n
    }

    /// Takes `n` waiting bytes away (all of them if fewer wait).
    pub fn advance(&mut self, n: usize) {
        let n = n.min(self.used);
        self.head = (self.head + n) % self.size.max(1);
        self.used -= n;
        self.read += n as u64;
    }

    /// Moves up to `out.len()` bytes into `out`.
    pub fn pop(&mut self, out: &mut [u8]) -> usize {
        let n = self.peek(out);
        self.advance(n);
        n
    }

    /// Moves the read position on by `n` bytes whatever is waiting, as hardware reading a mapped
    /// buffer does; reads the passed bytes into `out` (which is `n` long, the ring's size at most).
    pub fn sweep(&mut self, out: &mut [u8]) {
        let n = out.len().min(self.size);
        let first = n.min(self.size - self.head);
        self.mem.read_at(self.head, &mut out[..first]);
        if first < n {
            self.mem.read_at(0, &mut out[first..n]);
        }
        self.head = (self.head + n) % self.size.max(1);
        self.read += n as u64;
    }

    /// Writes `data` at the read position and moves on, as hardware filling a mapped buffer does.
    pub fn fill(&mut self, data: &[u8]) {
        let n = data.len().min(self.size);
        let first = n.min(self.size - self.head);
        self.mem.write_at(self.head, &data[..first]);
        if first < n {
            self.mem.write_at(0, &data[first..n]);
        }
        self.head = (self.head + n) % self.size.max(1);
        self.written += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_counts() {
        let mut r = Ring::new(VecMemory::new(8), 8);
        assert_eq!(r.push(&[1, 2, 3, 4, 5, 6]), 6);
        let mut out = [0u8; 4];
        assert_eq!(r.pop(&mut out), 4);
        assert_eq!(out, [1, 2, 3, 4]);
        assert_eq!(r.push(&[7, 8, 9, 10, 11]), 5);
        assert_eq!(r.free(), 1);
        let mut all = [0u8; 8];
        assert_eq!(r.pop(&mut all), 7);
        assert_eq!(&all[..7], &[5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(r.total_written(), 11);
        assert_eq!(r.total_read(), 11);
    }

    #[test]
    fn full_ring_takes_no_more() {
        let mut r = Ring::new(VecMemory::new(4), 4);
        assert_eq!(r.push(&[1; 9]), 4);
        assert_eq!(r.push(&[1]), 0);
    }

    #[test]
    fn sweep_reads_past_the_unwritten() {
        let mut r = Ring::new(VecMemory::new(4), 4);
        r.fill(&[1, 2, 3, 4, 5, 6]);
        let mut out = [0u8; 4];
        r.sweep(&mut out);
        assert_eq!(out, [1, 2, 3, 4]);
        assert_eq!(r.head(), 0);
    }
}
