// SPDX-License-Identifier: BSD-2-Clause
//! Kernel synchronization primitives.
//!
//! [`SpinLock`] is a ticket lock that masks interrupts on the holding CPU,
//! so state shared with interrupt handlers can use it. [`PreemptLock`] is
//! the same lock for state interrupt handlers never touch: holding it only
//! holds off preemption (FreeBSD's spin versus default mutexes), which
//! costs one per-CPU increment rather than masking interrupts (about 12 ns
//! a lock under bhyve), and leaves the profiler able to see inside it.
//! [`DelayLock`] holds off preemption too, but is not FIFO: a waiter
//! spins with backoff and whoever finds it free takes it, as on a FreeBSD
//! default mutex whose owner is running. The rest of the set
//! (sleepable mutexes, rw/sx locks, epoch) builds on the scheduler
//! (docs/ARCHITECTURE.md §5.1). [`PerCpuCounter`] and [`PerCpuStats`]
//! count without sharing cache lines between CPUs.

#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

extern crate alloc;

pub mod meter;
mod percpu;

pub use percpu::{PerCpuCounter, PerCpuStats, PerCpuU64, set_possible};

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering};

/// Spins between looks at the clock while a lock is awaited.
const STUCK_EVERY: u32 = 1 << 20;

/// The kernel's check on a long wait for a spinning lock (FreeBSD's "spin
/// lock held too long", `_mtx_lock_indefinite_check`): called every
/// [`STUCK_EVERY`] spins with the lock's address and when the wait began
/// (0 until the first call sets it), it panics once the wait is too long.
pub type StuckFn = fn(lock: usize, since: &mut u64);

static STUCK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Installs the check on long waits.
pub fn set_stuck_check(f: StuckFn) {
    STUCK.store(f as *mut (), Ordering::Release);
}

/// A waiter on `lock` has spun [`STUCK_EVERY`] more times.
#[cold]
#[inline(never)]
fn stuck(lock: usize, since: &mut u64) {
    let h = STUCK.load(Ordering::Acquire);
    if !h.is_null() {
        // SAFETY: only `set_stuck_check` stores here, a `StuckFn`.
        let f: StuckFn = unsafe { core::mem::transmute::<*mut (), StuckFn>(h) };
        f(lock, since);
    }
}

/// Counts a waiter's spins, looking at the clock every [`STUCK_EVERY`].
struct Spins {
    n: u32,
    since: u64,
}

impl Spins {
    const fn new() -> Self {
        Self { n: 0, since: 0 }
    }

    #[inline(always)]
    fn spin<L>(&mut self, lock: &L) {
        hal::spin_hint();
        self.n = self.n.wrapping_add(1);
        if self.n.is_multiple_of(STUCK_EVERY) {
            stuck(core::ptr::from_ref(lock) as usize, &mut self.since);
        }
    }
}

/// A FIFO ticket spin lock. Holding it masks interrupts on this CPU.
#[derive(Debug)]
pub struct SpinLock<T> {
    next: AtomicU32,
    serving: AtomicU32,
    value: UnsafeCell<T>,
}

// SAFETY: the lock serializes all access to `value`.
unsafe impl<T: Send> Sync for SpinLock<T> {}
// SAFETY: moving the lock moves the value.
unsafe impl<T: Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    /// A new unlocked lock.
    pub const fn new(value: T) -> Self {
        Self {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
            value: UnsafeCell::new(value),
        }
    }

    /// Masks interrupts and spins until the lock is held.
    pub fn lock(&self) -> SpinGuard<'_, T> {
        let irq = hal::irq::disable();
        // Relaxed: taking a ticket orders nothing; the Acquire load of
        // `serving` below is what synchronizes with the previous holder.
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        let mut spins = Spins::new();
        while self.serving.load(Ordering::Acquire) != ticket {
            spins.spin(self);
        }
        SpinGuard {
            lock: self,
            irq: Some(irq),
            _not_send: PhantomData,
        }
    }

    /// The value, through exclusive access to the lock (no locking needed).
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    /// Takes the lock only if nobody holds or waits for it.
    pub fn try_lock(&self) -> Option<SpinGuard<'_, T>> {
        let irq = hal::irq::disable();
        let serving = self.serving.load(Ordering::Relaxed);
        // Acquire on success pairs with the Release in the guard's drop.
        match self.next.compare_exchange(
            serving,
            serving.wrapping_add(1),
            Ordering::Acquire,
            Ordering::Relaxed,
        ) {
            Ok(_) => Some(SpinGuard {
                lock: self,
                irq: Some(irq),
                _not_send: PhantomData,
            }),
            Err(_) => {
                hal::irq::restore(irq);
                None
            }
        }
    }

    /// Breaks the lock and returns its value, for the panic path only,
    /// where the holder may be the code that panicked.
    ///
    /// # Safety
    ///
    /// No other code may run concurrently with the returned reference, and
    /// the lock must not be used normally afterwards.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn force(&self) -> &mut T {
        // SAFETY: the caller guarantees exclusive access.
        unsafe { &mut *self.value.get() }
    }
}

/// Proof that a [`SpinLock`] is held; releases it on drop.
#[derive(Debug)]
pub struct SpinGuard<'a, T> {
    lock: &'a SpinLock<T>,
    irq: Option<hal::irq::Saved>,
    /// Not `Send`: the interrupt state is restored on the CPU that saved
    /// it.
    _not_send: PhantomData<*const ()>,
}

// SAFETY: a shared guard gives out `&T` only, so sharing it between threads
// needs `T: Sync` (the lock itself asks only for `T: Send`).
unsafe impl<T: Sync> Sync for SpinGuard<'_, T> {}

impl<T> Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard proves the lock is held.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves the lock is held, exclusively.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        // Only the holder writes `serving`, so a plain store does (no
        // read-modify-write). Release publishes our writes to the next
        // holder.
        let s = self.lock.serving.load(Ordering::Relaxed);
        self.lock
            .serving
            .store(s.wrapping_add(1), Ordering::Release);
        if let Some(irq) = self.irq.take() {
            hal::irq::restore(irq);
        }
    }
}

/// Interrupts masked for as long as it lives, restored when it goes.
///
/// Each [`SpinGuard`] restores the state it found, so of two guards taken
/// with interrupts on, the first dropped before the second would unmask
/// them with the other lock still held: a preemption then, and a thread
/// spinning on that lock on this CPU never lets it go. Masking first, and
/// dropping this after both guards, makes their order not matter.
#[derive(Debug)]
pub struct IrqOff(Option<hal::irq::Saved>);

impl IrqOff {
    /// Masks interrupts on this CPU.
    #[must_use]
    pub fn new() -> Self {
        Self(Some(hal::irq::disable()))
    }
}

impl Default for IrqOff {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for IrqOff {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            hal::irq::restore(saved);
        }
    }
}

/// A FIFO ticket spin lock for state no interrupt handler touches: holding
/// it holds off preemption on this CPU, not interrupts. Taking it in an
/// interrupt handler could spin forever on the holder it interrupted, so
/// debug builds check that it never is.
#[derive(Debug)]
pub struct PreemptLock<T> {
    next: AtomicU32,
    serving: AtomicU32,
    value: UnsafeCell<T>,
}

// SAFETY: the lock serializes all access to `value`.
unsafe impl<T: Send> Sync for PreemptLock<T> {}
// SAFETY: moving the lock moves the value.
unsafe impl<T: Send> Send for PreemptLock<T> {}

impl<T> PreemptLock<T> {
    /// A new unlocked lock.
    pub const fn new(value: T) -> Self {
        Self {
            next: AtomicU32::new(0),
            serving: AtomicU32::new(0),
            value: UnsafeCell::new(value),
        }
    }

    /// Holds off preemption and spins until the lock is held.
    pub fn lock(&self) -> PreemptLockGuard<'_, T> {
        hal::critical::enter();
        debug_assert!(
            !hal::interrupt::active(),
            "a PreemptLock taken in an interrupt handler"
        );
        // As in `SpinLock::lock`.
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        let mut spins = Spins::new();
        while self.serving.load(Ordering::Acquire) != ticket {
            spins.spin(self);
        }
        PreemptLockGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// Takes the lock only if nobody holds or waits for it.
    pub fn try_lock(&self) -> Option<PreemptLockGuard<'_, T>> {
        hal::critical::enter();
        let serving = self.serving.load(Ordering::Relaxed);
        // As in `SpinLock::try_lock`.
        match self.next.compare_exchange(
            serving,
            serving.wrapping_add(1),
            Ordering::Acquire,
            Ordering::Relaxed,
        ) {
            Ok(_) => Some(PreemptLockGuard {
                lock: self,
                _not_send: PhantomData,
            }),
            Err(_) => {
                hal::critical::exit();
                None
            }
        }
    }

    /// The value, through exclusive access to the lock (no locking needed).
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

/// Proof that a [`PreemptLock`] is held; releases it on drop.
#[derive(Debug)]
pub struct PreemptLockGuard<'a, T> {
    lock: &'a PreemptLock<T>,
    /// Not `Send`: the critical section is left by the thread that entered
    /// it.
    _not_send: PhantomData<*const ()>,
}

// SAFETY: a shared guard gives out `&T` only, so sharing it between threads
// needs `T: Sync` (the lock itself asks only for `T: Send`).
unsafe impl<T: Sync> Sync for PreemptLockGuard<'_, T> {}

impl<T> Deref for PreemptLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard proves the lock is held.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for PreemptLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves the lock is held, exclusively.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for PreemptLockGuard<'_, T> {
    fn drop(&mut self) {
        // As in `SpinGuard`'s drop.
        let s = self.lock.serving.load(Ordering::Relaxed);
        self.lock
            .serving
            .store(s.wrapping_add(1), Ordering::Release);
        hal::critical::exit();
    }
}

/// A test-and-set spin lock for state no interrupt handler touches, not
/// FIFO: a waiter reads it with exponential backoff and takes it once it
/// looks free (FreeBSD's `__mtx_lock_sleep` spinning on a running owner,
/// `lock_delay`). Under contention the holder may take it straight back
/// rather than wait for every CPU in line, as on FreeBSD; for locks
/// taken in quick succession by the same threads, such as umtx's chains.
/// Holding it holds off preemption, as [`PreemptLock`].
#[derive(Debug)]
pub struct DelayLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the lock serializes all access to `value`.
unsafe impl<T: Send> Sync for DelayLock<T> {}
// SAFETY: moving the lock moves the value.
unsafe impl<T: Send> Send for DelayLock<T> {}

/// The longest backoff, in spin-loop hints: FreeBSD's
/// `lock_roundup_2(mp_ncpus) * 256`, set once the CPUs are counted.
static DELAY_MAX: AtomicU32 = AtomicU32::new(512);

/// Sets the backoff limit for `cpus` CPUs (`lock_delay_default_init`).
pub fn set_delay_cpus(cpus: usize) {
    let round = (cpus + 1).next_power_of_two();
    let max = u32::try_from(round * 256)
        .unwrap_or(u32::MAX)
        .min(i16::MAX as u32);
    DELAY_MAX.store(max, Ordering::Relaxed);
}

impl<T> DelayLock<T> {
    /// A new unlocked lock.
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Holds off preemption and spins until the lock is held.
    pub fn lock(&self) -> DelayLockGuard<'_, T> {
        hal::critical::enter();
        debug_assert!(
            !hal::interrupt::active(),
            "a DelayLock taken in an interrupt handler"
        );
        let mut delay = 1u32;
        let mut spins = Spins::new();
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Read, not written, while it is held: the holder's cache line
            // stays put.
            while self.locked.load(Ordering::Relaxed) {
                for _ in 0..delay {
                    spins.spin(self);
                }
                delay = delay
                    .saturating_mul(2)
                    .min(DELAY_MAX.load(Ordering::Relaxed));
            }
        }
        DelayLockGuard {
            lock: self,
            _not_send: PhantomData,
        }
    }

    /// The value, through exclusive access to the lock (no locking needed).
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

/// Proof that a [`DelayLock`] is held; releases it on drop.
#[derive(Debug)]
pub struct DelayLockGuard<'a, T> {
    lock: &'a DelayLock<T>,
    /// Not `Send`: the lock is released by the thread that took it.
    _not_send: PhantomData<*const ()>,
}

// SAFETY: a shared guard gives out `&T` only, so sharing it between threads
// needs `T: Sync` (the lock itself asks only for `T: Send`).
unsafe impl<T: Sync> Sync for DelayLockGuard<'_, T> {}

impl<T> Deref for DelayLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard proves the lock is held.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for DelayLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves the lock is held, exclusively.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for DelayLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        hal::critical::exit();
    }
}

/// A value set once, then read without locking.
#[derive(Debug)]
pub struct Once<T> {
    state: AtomicU8,
    value: UnsafeCell<Option<T>>,
}

const UNSET: u8 = 0;
const SETTING: u8 = 1;
const SET: u8 = 2;

// SAFETY: the value is written once, before `state` becomes SET with
// Release, and only read after observing SET with Acquire.
unsafe impl<T: Send + Sync> Sync for Once<T> {}

impl<T> Once<T> {
    /// An unset cell.
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(UNSET),
            value: UnsafeCell::new(None),
        }
    }

    /// Sets the value; returns it back if the cell was already set.
    pub fn set(&self, v: T) -> Result<(), T> {
        // Acquire/Relaxed: winning the race orders nothing yet; the
        // Release store below publishes the value.
        if self
            .state
            .compare_exchange(UNSET, SETTING, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(v);
        }
        // SAFETY: SETTING gives this caller exclusive access.
        unsafe { *self.value.get() = Some(v) };
        self.state.store(SET, Ordering::Release);
        Ok(())
    }

    /// The value, if set.
    pub fn get(&self) -> Option<&T> {
        if self.state.load(Ordering::Acquire) == SET {
            // SAFETY: SET means the value is written and never changes.
            unsafe { (*self.value.get()).as_ref() }
        } else {
            None
        }
    }
}

impl<T> Default for Once<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::sync::Arc;

    use super::*;

    static LOOKS: AtomicU32 = AtomicU32::new(0);

    fn count_looks(_: usize, since: &mut u64) {
        if *since == 0 {
            *since = 1;
        }
        LOOKS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn a_long_wait_is_looked_at() {
        set_stuck_check(count_looks);
        let lock = Arc::new(SpinLock::new(0u32));
        let held = lock.lock();
        let l = Arc::clone(&lock);
        let waiter = std::thread::spawn(move || *l.lock() += 1);
        // The waiter keeps asking while the lock stays held.
        while LOOKS.load(Ordering::SeqCst) < 3 {
            std::thread::yield_now();
        }
        drop(held);
        waiter.join().unwrap();
        assert_eq!(*lock.lock(), 1);
    }

    #[test]
    fn serializes_threads() {
        let lock = Arc::new(SpinLock::new(0u64));
        let threads: std::vec::Vec<_> = (0..4)
            .map(|_| {
                let lock = Arc::clone(&lock);
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        *lock.lock() += 1;
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*lock.lock(), 40_000);
    }

    #[test]
    fn delay_lock_serializes_threads() {
        set_delay_cpus(4);
        let lock = Arc::new(DelayLock::new(0u64));
        let threads: std::vec::Vec<_> = (0..4)
            .map(|_| {
                let lock = Arc::clone(&lock);
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        *lock.lock() += 1;
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*lock.lock(), 40_000);
    }

    #[test]
    fn delay_limit_follows_freebsd() {
        // `lock_roundup_2`: the next power of two above the count.
        for (cpus, max) in [(1, 512), (7, 2048), (8, 4096), (16, 8192), (1000, 32767)] {
            set_delay_cpus(cpus);
            assert_eq!(DELAY_MAX.load(Ordering::Relaxed), max, "{cpus} CPUs");
        }
    }

    #[test]
    fn once_sets_once() {
        let o = Once::new();
        assert_eq!(o.get(), None);
        assert_eq!(o.set(1), Ok(()));
        assert_eq!(o.set(2), Err(2));
        assert_eq!(o.get(), Some(&1));
    }

    #[test]
    fn try_lock_fails_when_held() {
        let lock = SpinLock::new(());
        let g = lock.lock();
        assert!(lock.try_lock().is_none());
        drop(g);
        assert!(lock.try_lock().is_some());
    }
}
