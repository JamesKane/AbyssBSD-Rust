// SPDX-License-Identifier: BSD-2-Clause
//! Wait queues: sleep until a condition holds.
//!
//! The waiter checks its condition with the queue locked and goes on the
//! queue in the same critical section; a waker changes the condition first
//! and then takes the queue lock to wake. So either the waiter sees the new
//! condition, or it is already queued when the waker looks: no wakeup is
//! lost.
//!
//! Behavior reference: sys/kern/subr_sleepqueue.c, sys/kern/kern_condvar.c.

use core::sync::atomic::Ordering;

use sync::SpinLock;

use crate::Thread;
use crate::list::ThreadList;
use crate::thread::State;

/// An interruptible sleep ended because the thread was interrupted
/// ([`Thread::interrupt`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interrupted;

/// Threads waiting for something.
#[derive(Debug)]
pub struct WaitQueue {
    waiters: SpinLock<ThreadList>,
}

impl WaitQueue {
    /// An empty queue.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            waiters: SpinLock::new(ThreadList::new()),
        }
    }

    /// Sleeps until `done` returns true. `done` runs with the queue locked
    /// (and interrupts masked), so it must be short and must not sleep;
    /// so that a wakeup is not lost, the thread is on the queue before the
    /// lock is released with `done` false.
    ///
    /// Once the thread has slept and been woken, `done` is also tried
    /// first without the lock, and the wait ends if it holds (what FreeBSD's
    /// `msleep` does: it returns from a wakeup without looking at the
    /// sleep queue again). `done` must therefore tolerate being run
    /// unlocked then, and run again when it returns false: it may consume
    /// what it waited for when it returns true, but must not publish
    /// "this thread is queued" or the like when it returns false.
    pub fn wait_until(&self, _s: &crate::Sleepable, mut done: impl FnMut() -> bool) {
        loop {
            // Mask interrupts before taking the queue lock, so they stay
            // masked from the check until the switch: a preemption between
            // queueing and switching would run the scheduler twice.
            let irq = hal::irq::disable();
            let mut q = self.waiters.lock();
            if done() {
                drop(q);
                hal::irq::restore(irq);
                return;
            }
            crate::lock::witness::check_sleep(hal::irq::were_enabled(&irq));
            let me = crate::current_arc();
            let (wmesg, since) = self.mark_asleep(&me, false);
            q.push_back(me);
            drop(q);
            crate::switch_away();
            hal::irq::restore(irq);
            crate::slept(wmesg, since);
            // Woken: whoever woke us took us off the queue. If what we
            // waited for is there, the queue's lock (a line the waker just
            // wrote) need not be taken to find out again.
            if done() {
                return;
            }
        }
    }

    /// Sleeps until `done` returns true, or until the thread is interrupted
    /// ([`Thread::interrupt`]; at once if it already is). `done` runs as in
    /// [`WaitQueue::wait_until`]. Before sleeping, `done` wins if both
    /// hold; once the thread has slept, an interruption wins, as FreeBSD's
    /// interruptible sleeps report a signal that came during the sleep even
    /// if the awaited event came too (a parent sees `SIGCHLD` interrupt its
    /// `wait4`).
    pub fn wait_until_interruptible(
        &self,
        _s: &crate::Sleepable,
        mut done: impl FnMut() -> bool,
    ) -> Result<(), Interrupted> {
        let me = crate::current_ref();
        let mut slept = false;
        loop {
            let irq = hal::irq::disable();
            let mut q = self.waiters.lock();
            if slept && me.is_interrupted() {
                drop(q);
                hal::irq::restore(irq);
                return Err(Interrupted);
            }
            if done() {
                drop(q);
                hal::irq::restore(irq);
                return Ok(());
            }
            if me.is_interrupted() {
                drop(q);
                hal::irq::restore(irq);
                return Err(Interrupted);
            }
            crate::lock::witness::check_sleep(hal::irq::were_enabled(&irq));
            let arc = crate::current_arc();
            let (wmesg, since) = self.mark_asleep(&arc, true);
            q.push_back(arc);
            me.wchan
                .store(core::ptr::from_ref(self).cast_mut(), Ordering::SeqCst);
            // An interrupt that read `wchan` before we published it set
            // the flag before it looked: see it now, and do not sleep.
            let raced = me.is_interrupted();
            if raced {
                let unqueued = q.remove(me);
                crate::mark_awake(&mut me.inner.lock(), State::Running);
                drop(q);
                drop(unqueued);
            } else {
                drop(q);
                crate::switch_away();
                slept = true;
            }
            // Whoever woke us unqueued us. An interrupt may still hold our
            // `wchan`: wait for it before the queue can go away.
            {
                let _abort = me.abort.lock();
                me.wchan.store(core::ptr::null_mut(), Ordering::SeqCst);
            }
            hal::irq::restore(irq);
            if !raced {
                crate::slept(wmesg, since);
            }
        }
    }

    /// Puts `t` (the current thread) to sleep here, with its wait message
    /// and this queue as its wait channel, interruptible or not. Returns
    /// the message and when the sleep began.
    fn mark_asleep(&self, t: &Thread, interruptible: bool) -> (&'static str, u64) {
        let mut inner = t.inner.lock();
        inner.state = State::Sleeping;
        inner.wmesg = inner.next_wmesg;
        inner.wchan = core::ptr::from_ref(self).addr();
        inner.sintr = interruptible;
        inner.slept_at = crate::platform_now();
        (inner.wmesg, inner.slept_at)
    }

    /// Unqueues `t` if it sleeps here (an interrupted sleeper).
    pub(crate) fn remove(&self, t: &Thread) -> Option<alloc::sync::Arc<Thread>> {
        self.waiters.lock().remove(t)
    }

    /// Wakes the longest waiter. Returns whether there was one.
    pub fn wake_one(&self) -> bool {
        let t = self.waiters.lock().pop_front();
        match t {
            Some(t) => {
                crate::make_runnable(t);
                true
            }
            None => false,
        }
    }

    /// Wakes every waiter. Returns how many there were. Only those asleep
    /// now, as FreeBSD's `wakeup`: taken off together, so threads that wake
    /// and sleep here again meanwhile wait for the next wakeup (waking one
    /// at a time until none is left never ends while they keep coming
    /// back).
    pub fn wake_all(&self) -> usize {
        let mut asleep = core::mem::replace(&mut *self.waiters.lock(), ThreadList::new());
        let mut n = 0;
        while let Some(t) = asleep.pop_front() {
            crate::make_runnable(t);
            n += 1;
        }
        n
    }

    /// Wakes every waiter ahead of the event they wait for, if that gains
    /// anything: the longest waiter's CPU is halted, or will be before the
    /// caller's work is done (its idle spin is the short one of an SMT
    /// sibling), so waking it later takes an interrupt and the time the
    /// CPU needs to come out of its halt, which the caller's remaining
    /// work overlaps if the wakeup comes now. A CPU in the long idle spin
    /// takes a thread at once whenever it comes, and one woken early
    /// there would only wait for the caller. Returns how many were woken.
    pub fn wake_all_if_halted(&self) -> usize {
        let halted = {
            let q = self.waiters.lock();
            q.iter().next().is_some_and(|t| {
                let last = t.inner.lock().cpu;
                crate::cpu(last).is_some_and(|c| {
                    c.halted.load(Ordering::Relaxed) || c.smt.load(Ordering::Relaxed)
                })
            })
        };
        if halted { self.wake_all() } else { 0 }
    }

    /// Number of waiters (racy; for diagnostics).
    pub fn waiters(&self) -> usize {
        self.waiters.lock().len()
    }
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}
