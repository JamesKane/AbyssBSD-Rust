// SPDX-License-Identifier: BSD-2-Clause
//! What the explore thread has been asked to do to a device, and whether
//! whoever asked is still to wait for it (FreeBSD's `re_enumerate_wait`).

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::device::Pending;

/// A device's request and whether it is still there.
#[derive(Debug, Default)]
pub(crate) struct Request {
    pending: AtomicU8,
    gone: AtomicBool,
    /// Gone because the explore thread is enumerating it again, and not
    /// yet done: whoever asked waits until the new device has its
    /// drivers.
    replacing: AtomicBool,
}

impl Request {
    /// What the explore thread has yet to do.
    pub(crate) fn pending(&self) -> Pending {
        Pending::of(self.pending.load(Ordering::Acquire))
    }

    /// Asks for `p` unless something else is asked already; `false` if it
    /// is.
    pub(crate) fn ask(&self, p: Pending) -> bool {
        self.pending
            .compare_exchange(
                Pending::Done as u8,
                p as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// The explore thread has done what was asked. A device it replaced
    /// is from now one that left: nothing visits it again.
    pub(crate) fn done(&self) {
        self.pending.store(Pending::Done as u8, Ordering::Release);
        self.replacing.store(false, Ordering::Release);
    }

    pub(crate) fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }

    pub(crate) fn set_gone(&self) {
        self.gone.store(true, Ordering::Release);
    }

    /// [`Request::set_gone`] for a device being enumerated again, before
    /// [`Request::done`].
    pub(crate) fn set_replaced(&self) {
        // Before `gone`, so no waiter sees it gone and not being
        // replaced.
        self.replacing.store(true, Ordering::Release);
        self.set_gone();
    }

    /// Whether whoever asked is still to wait: something is pending that
    /// the explore thread will finish.
    pub(crate) fn is_awaited(&self) -> bool {
        // `pending` first: once it reads as asked, a device already
        // replaced and done reads as gone and not being replaced.
        self.pending() != Pending::Done
            && (!self.is_gone() || self.replacing.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_device_is_waited_for_until_done() {
        let r = Request::default();
        assert!(r.ask(Pending::SetConfig));
        assert!(r.is_awaited());
        // The new device is not in place or has no drivers yet.
        r.set_replaced();
        assert!(r.is_gone());
        assert!(r.is_awaited());
        r.done();
        assert!(!r.is_awaited());
    }

    #[test]
    fn a_request_on_a_device_already_replaced_is_not_waited_for() {
        let r = Request::default();
        assert!(r.ask(Pending::SetConfig));
        r.set_replaced();
        r.done();
        // Another thread, which found the device before it was replaced:
        // the explore thread never sees this request.
        assert!(r.ask(Pending::Start));
        assert!(!r.is_awaited());
    }

    #[test]
    fn a_device_that_left_is_not_waited_for() {
        let r = Request::default();
        assert!(r.ask(Pending::PowerOff));
        r.set_gone();
        assert!(!r.is_awaited());
    }
}
