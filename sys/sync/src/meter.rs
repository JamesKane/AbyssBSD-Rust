// SPDX-License-Identifier: BSD-2-Clause
//! What a user's sockets, pipes, and the like add up to, for the per-user limits
//! (`RLIMIT_SBSIZE`): the counter a socket buffer charges (FreeBSD's `chgsbsize` on the
//! creator's `uidinfo`), and where a new unix-domain socket finds it.
//!
//! Behavior reference: sys/kern/kern_resource.c (`chglimit`, `chgsbsize`).

use alloc::sync::Arc;

use crate::SpinLock;

/// One user's total of something.
pub trait Meter: Send + Sync + core::fmt::Debug {
    /// Changes the total by `diff`; with `limited`, a rise that would pass the limit of the
    /// calling thread is refused (`chglimit`), and the total is left as it was.
    fn change(&self, diff: i64, limited: bool) -> bool;
}

/// Finds the meter a new socket buffer is charged to.
pub trait Source: Sync {
    /// The calling process's user's socket buffer total, if there is a process.
    fn sockbuf(&self) -> Option<Arc<dyn Meter>>;
}

static SOURCE: SpinLock<Option<&'static dyn Source>> = SpinLock::new(None);

/// Installs where socket buffers find their meter.
pub fn set_source(source: &'static dyn Source) {
    *SOURCE.lock() = Some(source);
}

/// The meter for a socket buffer made now, by the calling process.
#[must_use]
pub fn sockbuf() -> Option<Arc<dyn Meter>> {
    let s = *SOURCE.lock();
    s.and_then(Source::sockbuf)
}
