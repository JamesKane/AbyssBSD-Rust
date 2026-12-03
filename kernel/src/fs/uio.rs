// SPDX-License-Identifier: BSD-2-Clause
//! A transfer to or from user memory: the buffers of `read`, `write`, and
//! their vector forms, as a [`vfs::Uio`].
//!
//! A fault part-way leaves what was moved moved; the caller reports the
//! count if there is one, as FreeBSD's `dofileread` does for an
//! interrupted transfer.

use alloc::vec::Vec;

use abi::errno::Errno;
use abi::uio::{IOV_MAX, Iovec};

use crate::uaccess::{self, Plain, UserPtr};

// SAFETY: two `u64`s, no padding, any bits valid.
unsafe impl Plain for Iovec {}
// SAFETY: integers only, the tail padding an explicit field; any bits
// valid.
unsafe impl Plain for abi::fcntl::Flock {}
// SAFETY: integers and byte arrays, the padding an explicit field; any
// bits valid.
unsafe impl Plain for abi::mount::Xvfsconf {}

/// User buffers, consumed from the front.
#[derive(Clone)]
pub(crate) struct UserIo {
    iov: Buffers,
    /// The first buffer not yet used up.
    at: usize,
    resid: usize,
}

/// The buffers: one (`read`, `write`) kept inline, so the common calls
/// allocate nothing, or a vector's.
#[derive(Clone)]
enum Buffers {
    One(Iovec),
    Many(Vec<Iovec>),
}

impl Buffers {
    fn get_mut(&mut self, i: usize) -> Option<&mut Iovec> {
        match self {
            Self::One(v) => (i == 0).then_some(v),
            Self::Many(v) => v.get_mut(i),
        }
    }
}

impl UserIo {
    /// One buffer of `len` bytes at `base`.
    pub(crate) fn one(base: u64, len: u64) -> Result<Self, Errno> {
        let resid = usize::try_from(len)
            .ok()
            .filter(|&l| isize::try_from(l).is_ok())
            .ok_or(Errno::EINVAL)?;
        Ok(Self {
            iov: Buffers::One(Iovec {
                iov_base: base,
                iov_len: len,
            }),
            at: 0,
            resid,
        })
    }

    /// The `iovcnt` buffers described at `iov`.
    pub(crate) fn vector(iov: u64, iovcnt: u64) -> Result<Self, Errno> {
        let n = usize::try_from(iovcnt)
            .ok()
            .filter(|&n| n <= IOV_MAX)
            .ok_or(Errno::EINVAL)?;
        // One buffer, the usual `sendmsg` and `recvmsg`, is kept inline
        // as `read`'s is (FreeBSD's `UIO_SMALLIOV` keeps a few on the
        // stack).
        if n == 1 {
            let e = UserPtr::<Iovec>::new(iov).read()?;
            return Self::one(e.iov_base, e.iov_len);
        }
        let mut v = Vec::new();
        v.try_reserve_exact(n).map_err(|_| Errno::ENOMEM)?;
        let mut resid: usize = 0;
        for i in 0..n {
            let at = iov + (i * size_of::<Iovec>()) as u64;
            let e = UserPtr::<Iovec>::new(at).read()?;
            resid = usize::try_from(e.iov_len)
                .ok()
                .and_then(|l| resid.checked_add(l))
                .filter(|&t| isize::try_from(t).is_ok())
                .ok_or(Errno::EINVAL)?;
            v.push(e);
        }
        Ok(Self {
            iov: Buffers::Many(v),
            at: 0,
            resid,
        })
    }

    /// The buffers left, as (base, length) pairs (AIO's checks of a disk
    /// request's shape).
    pub(crate) fn segments(&self) -> Vec<(u64, u64)> {
        let all: &[Iovec] = match &self.iov {
            Buffers::One(v) => core::slice::from_ref(v),
            Buffers::Many(v) => v,
        };
        all.iter()
            .skip(self.at)
            .map(|v| (v.iov_base, v.iov_len))
            .collect()
    }

    /// Consumes the first `n` bytes without touching user memory: what a
    /// transfer of `n` bytes leaves, for one resumed from a copy taken
    /// before it (an AIO socket send, which copies in more than it sends).
    pub(crate) fn skip(&mut self, n: usize) {
        let _ = self.each(n, |_, _, _| Ok(()));
    }

    /// The first `n` bytes of these buffers, at most `max`, read back
    /// from user memory: what a copy made before a transfer of `n` bytes
    /// saw (`ktrgenio`'s). It stops at a fault.
    pub(crate) fn first_bytes(mut self, n: usize, max: usize) -> Vec<u8> {
        let n = n.min(max);
        let mut out = alloc::vec![0; n];
        let got = self.each(n, |user, from, k| {
            uaccess::copy_in(&mut out[from..from + k], user).map_err(|_| Errno::EFAULT)
        });
        if got.is_err() {
            out.clear();
        }
        out
    }

    /// Calls `f` with each user range in turn, up to `len` bytes, and
    /// consumes what it reports done.
    fn each(
        &mut self,
        len: usize,
        mut f: impl FnMut(u64, usize, usize) -> Result<(), Errno>,
    ) -> Result<usize, Errno> {
        let want = len.min(self.resid);
        let mut done = 0;
        while done < want {
            let Some(v) = self.iov.get_mut(self.at) else {
                break;
            };
            let n = usize::try_from(v.iov_len)
                .unwrap_or(usize::MAX)
                .min(want - done);
            if n == 0 {
                self.at += 1;
                continue;
            }
            f(v.iov_base, done, n)?;
            v.iov_base += n as u64;
            v.iov_len -= n as u64;
            self.resid -= n;
            done += n;
        }
        Ok(done)
    }
}

impl vfs::Uio for UserIo {
    fn resid(&self) -> usize {
        self.resid
    }

    fn copy_out(&mut self, data: &[u8]) -> Result<usize, Errno> {
        self.each(data.len(), |user, from, n| {
            uaccess::copy_out(user, &data[from..from + n]).map_err(|_| Errno::EFAULT)
        })
    }

    fn copy_in(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        let len = buf.len();
        self.each(len, |user, from, n| {
            uaccess::copy_in(&mut buf[from..from + n], user).map_err(|_| Errno::EFAULT)
        })
    }

    fn copy_out_page(&mut self, page: vm::object::PageBytes<'_>) -> Result<usize, Errno> {
        self.each(page.len(), |user, from, n| {
            uaccess::copy_out_page(user, page.sub(from, n)).map_err(|_| Errno::EFAULT)
        })
    }

    fn copy_in_page(&mut self, page: vm::object::PageBytes<'_>) -> Result<usize, Errno> {
        self.each(page.len(), |user, from, n| {
            uaccess::copy_in_page(page.sub(from, n), user).map_err(|_| Errno::EFAULT)
        })
    }
}
