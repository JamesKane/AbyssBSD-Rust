// SPDX-License-Identifier: BSD-2-Clause
//! Kernel threads.

use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use hal::CpuId;
use sync::SpinLock;

use crate::Stack;
use crate::list::Link;
use crate::wait::WaitQueue;

/// A thread ID, unique for the life of the system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tid(pub u64);

/// A scheduling priority: lower is more urgent, as in FreeBSD.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Priority(u8);

impl Priority {
    /// Interrupt threads.
    pub const INTERRUPT: Self = Self(16);
    /// Real-time kernel threads.
    pub const REALTIME: Self = Self(48);
    /// Ordinary kernel threads.
    pub const KERNEL: Self = Self(80);
    /// The best time-sharing priority.
    pub const TIMESHARE: Self = Self(120);
    /// Idle-class work.
    pub const IDLE: Self = Self(224);
    /// The per-CPU idle threads, which never sit on a run queue.
    pub const IDLE_THREAD: Self = Self(255);

    /// `p` as a priority.
    #[must_use]
    pub const fn new(p: u8) -> Self {
        Self(p)
    }

    /// The number.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Whether `self` should run before `other`.
    #[must_use]
    pub const fn beats(self, other: Self) -> bool {
        self.0 < other.0
    }
}

/// What a thread is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Created, never run.
    New,
    /// On a run queue.
    Runnable,
    /// On a CPU.
    Running,
    /// On a wait queue.
    Sleeping,
    /// Exited; waiting to be reaped.
    Dead,
}

/// Scheduling state, under the thread's lock.
#[derive(Debug)]
pub(crate) struct Inner {
    pub(crate) state: State,
    /// The effective priority: `base`, or better while lent by waiters on
    /// a mutex this thread holds.
    pub(crate) priority: Priority,
    /// The priority the thread asked for.
    pub(crate) base: Priority,
    /// A better priority lent to the thread by user threads it keeps
    /// waiting (priority-inheritance and -protection mutexes; FreeBSD's
    /// `td_lend_user_pri`).
    pub(crate) user_lent: Option<Priority>,
    /// The mutex the thread is blocked on, for priority propagation.
    pub(crate) blocked_on: *const crate::lock::MutexCore,
    /// Mutexes this thread owns that have waiters, for priority
    /// un-lending (FreeBSD's `td_contested`).
    pub(crate) contested: Contested,
    /// The CPU the thread last ran on, or is queued for.
    pub(crate) cpu: CpuId,
    /// Pinned to one CPU.
    pub(crate) bound: Option<CpuId>,
    /// When the thread last went on a CPU, in platform time.
    pub(crate) since: u64,
    /// Time-sharing state, for threads in the time-sharing range.
    pub(crate) ts: Option<crate::ts::Usage>,
    /// The recent CPU share (ULE's `ts_ticks` window), in `pctcpu::HZ`
    /// ticks.
    pub(crate) pct: crate::pctcpu::PctCpu,
    /// What the sleep in progress waits for (`td_wmesg`; empty when the
    /// thread is not asleep), and what its next sleeps are called (set
    /// by [`crate::wait_message`]).
    pub(crate) wmesg: &'static str,
    pub(crate) next_wmesg: &'static str,
    /// The queue of the sleep in progress (`td_wchan`), 0 when awake.
    pub(crate) wchan: usize,
    /// The sleep in progress may be interrupted (`TDF_SINTR`).
    pub(crate) sintr: bool,
    /// When the thread last went to sleep, in platform time
    /// (`td_slptick`); 0 while it has not slept since it woke.
    pub(crate) slept_at: u64,
}

/// A small set of mutexes (see [`Inner::contested`]).
#[derive(Debug)]
pub(crate) struct Contested {
    items: [*const crate::lock::MutexCore; Self::CAPACITY],
    len: usize,
}

impl Contested {
    /// Beyond this many contested mutexes held at once, further ones are
    /// not tracked: their waiters still lend priority, but releasing
    /// another mutex may drop it early. Holding this many is a bug anyway.
    const CAPACITY: usize = 16;

    const fn new() -> Self {
        Self {
            items: [core::ptr::null(); Self::CAPACITY],
            len: 0,
        }
    }

    pub(crate) fn insert(&mut self, m: *const crate::lock::MutexCore) {
        if !self.items[..self.len].contains(&m) && self.len < Self::CAPACITY {
            self.items[self.len] = m;
            self.len += 1;
        }
    }

    pub(crate) fn remove(&mut self, m: *const crate::lock::MutexCore) {
        if let Some(i) = self.items[..self.len].iter().position(|&x| x == m) {
            self.len -= 1;
            self.items[i] = self.items[self.len];
        }
    }

    /// A copy, to examine without the thread's lock.
    pub(crate) fn snapshot(&self) -> ([*const crate::lock::MutexCore; Self::CAPACITY], usize) {
        (self.items, self.len)
    }
}

/// What happened to a thread, for time-sharing accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// Woken, about to be queued.
    Woken,
    /// Coming off its CPU; `requeued` if it goes back on a run queue.
    Descheduled { requeued: bool },
    /// Coming off its run queue onto a CPU.
    Scheduled,
    /// Still waiting on a run queue (aging).
    Waiting,
}

impl Inner {
    /// The priority the thread runs at unless a kernel mutex's waiter
    /// lends it a better one: its base, or what user threads lent it.
    pub(crate) fn floor(&self) -> Priority {
        match self.user_lent {
            Some(l) if l.beats(self.base) => l,
            _ => self.base,
        }
    }

    /// Updates time-sharing state for `ev` at `now` and recomputes the base
    /// priority; the effective priority follows unless a mutex waiter lent
    /// a better one. Returns the effective priority.
    pub(crate) fn account(&mut self, ev: Event, now: u64, window: u64, step: u64) -> Priority {
        if let Some(u) = &mut self.ts {
            match ev {
                Event::Woken => {
                    u.update(now, false, window);
                    u.enqueue(now);
                }
                Event::Descheduled { requeued } => {
                    u.update(now, true, window);
                    if requeued {
                        u.enqueue(now);
                    }
                }
                Event::Scheduled => {
                    u.update(now, false, window);
                    u.dequeue();
                }
                Event::Waiting => u.update(now, false, window),
            }
            let base = u.priority(now, step);
            let lent = self.priority.beats(self.floor());
            self.base = base;
            let floor = self.floor();
            if !lent || floor.beats(self.priority) {
                self.priority = floor;
            }
        }
        self.priority
    }
}

/// What [`Thread::report`] tells.
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub state: State,
    /// The wait message and channel of the sleep in progress (`""` and 0
    /// when the thread is not asleep).
    pub wmesg: &'static str,
    pub wchan: usize,
    /// The sleep may be interrupted by a signal (`TDF_SINTR`).
    pub interruptible: bool,
    /// When the thread went to sleep, in platform time; 0 if it is not
    /// asleep.
    pub slept_at: u64,
    /// The effective, base, and user-mode priorities (`td_priority`,
    /// `td_base_pri`, `td_user_pri`).
    pub priority: Priority,
    pub base: Priority,
    pub user: Priority,
    /// Recent CPU share, a fraction of [`crate::pctcpu::FSCALE`].
    pub pctcpu: u32,
    /// The CPU it runs on or last ran on.
    pub cpu: CpuId,
    /// A per-CPU idle thread.
    pub idle: bool,
}

/// A fixed-size thread name.
#[derive(Clone, Copy)]
pub struct Name {
    bytes: [u8; 24],
    len: u8,
}

impl Name {
    fn new(s: &str) -> Self {
        let mut bytes = [0; 24];
        // Truncate at a character boundary.
        let mut len = s.len().min(bytes.len());
        while !s.is_char_boundary(len) {
            len -= 1;
        }
        bytes[..len].copy_from_slice(&s.as_bytes()[..len]);
        Self {
            bytes,
            len: u8::try_from(len).unwrap_or(0),
        }
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("?")
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

/// What a new thread runs.
pub(crate) enum Entry {
    /// A closure, which returns when the thread is done.
    Closure(Box<dyn FnOnce(&crate::Sleepable) + Send>),
    /// A function that never returns (it leaves for user mode), with its
    /// argument: nothing is left to free on a stack it abandons.
    Raw(fn(&crate::Sleepable, usize) -> !, usize),
}

/// A thread's saved FP/SIMD registers (`hal::fpu`).
pub(crate) struct FpuArea {
    ptr: core::ptr::NonNull<u8>,
    layout: core::alloc::Layout,
}

impl FpuArea {
    /// A save area holding the initial state, or `None` when out of
    /// memory.
    pub(crate) fn new() -> Option<Self> {
        let layout =
            core::alloc::Layout::from_size_align(hal::fpu::area_size().max(16), hal::fpu::ALIGN)
                .ok()?;
        // SAFETY: nonzero size.
        let ptr = core::ptr::NonNull::new(unsafe { alloc::alloc::alloc(layout) })?;
        // SAFETY: a fresh allocation of the right size and alignment.
        unsafe { hal::fpu::init(ptr.as_ptr()) };
        // The image a thread dropped to the initial state loads from:
        // no thread has an area without it.
        if crate::fpu::initial().is_null() {
            // SAFETY: allocated just above with this layout.
            unsafe { alloc::alloc::dealloc(ptr.as_ptr(), layout) };
            return None;
        }
        Some(Self { ptr, layout })
    }

    pub(crate) fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }
}

impl Drop for FpuArea {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { alloc::alloc::dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

/// The sections in which a lock's waiter looks at the lock's owner: the
/// adaptive spins ask whether it is running, and priority lending walks
/// from owner to owner. An owner named by a lock is alive, but the look
/// comes a moment after the lock's word was read, and by then the owner
/// may have released, exited, and been dropped. FreeBSD's waiters do the
/// same with nothing held (`TD_IS_RUNNING(owner)` in `__mtx_lock_sleep`):
/// its thread structures are never returned to the allocator's pool of
/// free memory. Here a thread's memory is freed only once every section
/// that began before its last reference went has ended ([`Thread`]'s
/// `Drop`).
pub(crate) static OWNERS: crate::lock::Epoch = crate::lock::Epoch::new();

/// A section of [`OWNERS`], with interrupts masked for its length (a few
/// instructions): an interrupt handler on this CPU then never runs inside
/// one, so a thread whose last reference a handler drops (a wakeup's own
/// reference, after the thread ran and exited elsewhere) waits only for
/// other CPUs' sections, which end.
pub(crate) struct OwnersSection {
    section: Option<crate::lock::EpochGuard<'static>>,
    irq: Option<hal::irq::Saved>,
}

impl OwnersSection {
    pub(crate) fn enter() -> Self {
        let irq = hal::irq::disable();
        Self {
            section: Some(OWNERS.enter()),
            irq: Some(irq),
        }
    }
}

impl Drop for OwnersSection {
    fn drop(&mut self) {
        // The section ends before interrupts come back.
        drop(self.section.take());
        if let Some(irq) = self.irq.take() {
            hal::irq::restore(irq);
        }
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        // The sections are a few instructions with interrupts masked
        // (`OwnersSection`), so this is a short spin in any context but
        // inside a section itself, and but with a thread's lock held
        // that a section's propagation wants: no holder of a thread's
        // last reference has either.
        OWNERS.synchronize(hal::spin_hint);
    }
}

/// What `getrusage` counts per thread besides its switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tally {
    /// A page fault that needed no input (`ru_minflt`).
    MinorFault,
    /// A page fault that read from a file or the swap device
    /// (`ru_majflt`).
    MajorFault,
    /// A signal handler entered (`ru_nsignals`).
    Signal,
}

impl Tally {
    /// How many there are.
    pub const COUNT: usize = 3;
}

/// A kernel thread. `#[repr(C)]`, its architecture block first: the HAL
/// finds that at the thread pointer it is given (`hal::ThreadLocal`).
#[repr(C)]
pub struct Thread {
    hal: hal::ThreadLocal,
    tid: Tid,
    name: Name,
    pub(crate) inner: SpinLock<Inner>,
    /// Membership in one run queue, wait queue, or the zombie list.
    pub(crate) link: UnsafeCell<Link>,
    /// Saved registers while not running. Written by the switch code on
    /// the CPU leaving the thread, read by the CPU resuming it after
    /// `on_cpu` clears.
    pub(crate) context: UnsafeCell<hal::Context>,
    /// Set while a CPU is running the thread or still saving its context.
    pub(crate) on_cpu: AtomicBool,
    pub(crate) idle: bool,
    pub(crate) stack: SpinLock<Option<Stack>>,
    /// The body, taken when the thread first runs.
    pub(crate) entry: SpinLock<Option<Entry>>,
    pub(crate) exited: AtomicBool,
    pub(crate) joiners: WaitQueue,
    /// CPU time consumed, in platform time units.
    pub(crate) runtime: AtomicU64,
    pub(crate) switches: AtomicU64,
    /// Switches away because the thread slept (`ru_nvcsw`) and because it
    /// was preempted (`ru_nivcsw`).
    pub(crate) voluntary: AtomicU64,
    pub(crate) involuntary: AtomicU64,
    /// What else `getrusage` counts per thread, by [`Tally`].
    pub(crate) tallies: [AtomicU64; Tally::COUNT],
    /// Statistics-clock ticks that found the thread in user mode, in the
    /// kernel, and in an interrupt thread (`td_uticks`, `td_sticks`,
    /// `td_iticks`): how its run time divides (`calcru`).
    pub(crate) stat_ticks: [AtomicU64; 3],
    /// The user and system times last reported, and the run time they
    /// divided (`rux_uu`, `rux_su`, `rux_tu`), in microseconds: reports
    /// never go back (`calcru1`).
    reported: SpinLock<[u64; 3]>,
    /// Locks held, for the witness and priority un-lending. Only the
    /// thread itself touches it.
    pub(crate) held: UnsafeCell<crate::lock::witness::Held>,
    /// FP/SIMD state, for threads that use it. Written by the CPU switching
    /// the thread out, read by the one switching it in (the `on_cpu`
    /// handoff orders the two).
    pub(crate) fpu: Option<FpuArea>,
    /// Who owns the registers (`crate::fpu`).
    pub(crate) fpu_state: core::sync::atomic::AtomicU8,
    /// The user address space the thread runs in, if any. Written only by
    /// the thread itself ([`crate::set_address_space`]); read by the CPU
    /// switching it in (the `on_cpu` handoff orders the two).
    pub(crate) space: UnsafeCell<Option<alloc::sync::Arc<dyn crate::AddressSpace>>>,
    /// Where `space`'s value is (null with none), as `owner_at` is for
    /// `owner`. Written with `space`.
    pub(crate) space_at: AtomicPtr<()>,
    /// The top of the kernel stack, where traps from user mode land (0 for
    /// threads on a borrowed stack, which never enter user mode).
    pub(crate) kstack_top: u64,
    /// The user thread registers (`hal::user::tls` and `tls2`) while the
    /// thread is off CPU (same rules as `space`).
    pub(crate) tls: UnsafeCell<[u64; 2]>,
    /// The hardware breakpoints and watchpoints a debugger set for the thread
    /// (`hal::user::load_debug`), loaded as it is switched in; none for almost every thread.
    /// Written by the thread itself, or by another while this one is off CPU and held there
    /// ([`Thread::while_asleep`]).
    pub(crate) debug: UnsafeCell<Option<Box<[u64; hal::user::DEBUG_WORDS]>>>,
    /// What the kernel runs the thread for (its process), opaque here.
    /// Written only by the thread itself.
    pub(crate) owner: UnsafeCell<Option<alloc::sync::Arc<dyn core::any::Any + Send + Sync>>>,
    /// Where `owner`'s value is (null with none), so that finding it is
    /// one load: through `owner` it is the value's alignment out of its
    /// vtable first. Written with `owner`.
    pub(crate) owner_at: AtomicPtr<()>,
    /// Work to do before the thread next returns to user mode, as bits
    /// the kernel defines (FreeBSD's `td_ast`).
    pub(crate) ast: AtomicU32,
    /// Set by [`Thread::interrupt`]: interruptible sleeps end at once
    /// until the kernel clears it.
    pub(crate) interrupted: AtomicBool,
    /// The queue of the interruptible sleep in progress, or null; set by
    /// the sleeper under the queue's lock.
    pub(crate) wchan: AtomicPtr<WaitQueue>,
    /// Held by [`Thread::interrupt`] while it uses `wchan`, and taken by a
    /// sleeper before it leaves an interruptible sleep, so the queue
    /// outlives every use of the pointer.
    pub(crate) abort: SpinLock<()>,
}

// SAFETY: `link` is protected by the owning list's lock, `context`, `fpu`,
// and `space` by the `on_cpu` handoff, and `held` (and writes to `space`)
// only by the thread itself (see
// the field docs); `Inner::blocked_on` is read under the thread lock and
// points at a mutex that outlives the wait; everything else is atomic or
// locked.
unsafe impl Sync for Thread {}
// SAFETY: as above.
unsafe impl Send for Thread {}

static NEXT_TID: AtomicU64 = AtomicU64::new(100_000);

impl Thread {
    pub(crate) fn new(
        name: &str,
        priority: Priority,
        cpu: CpuId,
        stack: Option<Stack>,
        entry: Option<Entry>,
        idle: bool,
    ) -> Self {
        Self::with_fpu(name, priority, cpu, stack, entry, idle, None)
    }

    pub(crate) fn with_fpu(
        name: &str,
        priority: Priority,
        cpu: CpuId,
        stack: Option<Stack>,
        entry: Option<Entry>,
        idle: bool,
        fpu: Option<FpuArea>,
    ) -> Self {
        let context = match &stack {
            Some(s) => hal::Context::init(s.top, crate::thread_start, 0),
            None => hal::Context::default(),
        };
        let kstack_top = stack.as_ref().map_or(0, |s| s.top);
        Self {
            hal: hal::ThreadLocal::new(),
            // Relaxed: uniqueness is all that matters.
            tid: Tid(NEXT_TID.fetch_add(1, Ordering::Relaxed)),
            name: Name::new(name),
            inner: SpinLock::new(Inner {
                state: State::New,
                priority,
                base: priority,
                user_lent: None,
                blocked_on: core::ptr::null(),
                contested: Contested::new(),
                cpu,
                bound: None,
                since: 0,
                ts: (priority >= Priority::TIMESHARE && priority < Priority::IDLE)
                    .then(|| crate::ts::Usage::new(priority.get() - Priority::TIMESHARE.get(), 0)),
                pct: crate::pctcpu::PctCpu::new(crate::hz_now()),
                wmesg: "",
                next_wmesg: "",
                wchan: 0,
                sintr: false,
                slept_at: 0,
            }),
            link: UnsafeCell::new(Link::new()),
            context: UnsafeCell::new(context),
            on_cpu: AtomicBool::new(false),
            idle,
            stack: SpinLock::new(stack),
            entry: SpinLock::new(entry),
            exited: AtomicBool::new(false),
            joiners: WaitQueue::new(),
            runtime: AtomicU64::new(0),
            reported: SpinLock::new([0; 3]),
            switches: AtomicU64::new(0),
            voluntary: AtomicU64::new(0),
            involuntary: AtomicU64::new(0),
            tallies: [const { AtomicU64::new(0) }; Tally::COUNT],
            stat_ticks: [const { AtomicU64::new(0) }; 3],
            held: UnsafeCell::new(crate::lock::witness::Held::new()),
            fpu,
            fpu_state: core::sync::atomic::AtomicU8::new(crate::fpu::AREA),
            space: UnsafeCell::new(None),
            space_at: AtomicPtr::new(core::ptr::null_mut()),
            kstack_top,
            tls: UnsafeCell::new([0; 2]),
            debug: UnsafeCell::new(None),
            owner: UnsafeCell::new(None),
            owner_at: AtomicPtr::new(core::ptr::null_mut()),
            ast: AtomicU32::new(0),
            interrupted: AtomicBool::new(false),
            wchan: AtomicPtr::new(core::ptr::null_mut()),
            abort: SpinLock::new(()),
        }
    }

    /// The thread's ID.
    #[must_use]
    pub fn tid(&self) -> Tid {
        self.tid
    }

    /// The thread's name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// The current state.
    #[must_use]
    pub fn state(&self) -> State {
        self.inner.lock().state
    }

    /// The current priority.
    #[must_use]
    pub fn priority(&self) -> Priority {
        self.inner.lock().priority
    }

    /// The CPU the thread last ran on.
    #[must_use]
    pub fn last_cpu(&self) -> CpuId {
        self.inner.lock().cpu
    }

    /// Runs `f` while the thread is off every CPU, and stays so: `None`,
    /// without running it, if the thread is running or still being
    /// switched out. A thread that sleeps, or waits on a run queue, is
    /// switched in only by code that takes the lock this holds (a wakeup
    /// to make it runnable; the switch, after it claims the thread and
    /// before it loads anything of it), so the thread's saved state (its
    /// floating point area, its thread pointers) is not loaded or saved
    /// while `f` runs. `f` runs under a spin lock: it must not sleep.
    pub fn while_asleep<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        let inner = self.inner.lock();
        let off = matches!(inner.state, State::Sleeping | State::Runnable)
            && !self.on_cpu.load(Ordering::Acquire);
        if !off {
            return None;
        }
        let r = f();
        drop(inner);
        Some(r)
    }

    /// Runs `f` with the frame pointer the thread was switched out with
    /// (where a walk of its kernel stack starts) and the top of that
    /// stack, which cannot be freed while `f` runs. `None`, without
    /// running `f`, while a CPU runs the thread (its stack changes as one
    /// looks: FreeBSD's `KKST_STATE_RUNNING`) and for a thread with no
    /// stack of its own or whose stack is freed already.
    ///
    /// The thread may be switched in and out again while `f` runs: the
    /// frame pointer is then a stale one, and the stack's contents change
    /// under `f`. `f` runs under a spin lock: it must be short and must
    /// not sleep.
    pub fn with_saved_stack<R>(&self, f: impl FnOnce(u64, u64) -> R) -> Option<R> {
        if self.on_cpu.load(Ordering::Acquire) {
            return None;
        }
        // The reaper frees the stack only after it took it out under
        // this lock.
        let stack = self.stack.lock();
        let top = stack.as_ref()?.top;
        // SAFETY: the context is inside this thread, alive as long as
        // `self`. A switch of the thread on another CPU may write the
        // word meanwhile, which the volatile load allows: no reference
        // to the context is made.
        let fp = unsafe { hal::Context::frame_pointer_racy(self.context.get()) };
        Some(f(fp, top))
    }

    /// Whether this is a per-CPU idle thread.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.idle
    }

    /// Whether the thread has exited.
    #[must_use]
    pub fn has_exited(&self) -> bool {
        // Acquire pairs with the Release in `exit`, so the thread's last
        // writes are visible to whoever saw it exit.
        self.exited.load(Ordering::Acquire)
    }

    /// Waits for the thread to exit.
    pub fn join(&self, s: &crate::Sleepable) {
        self.joiners.wait_until(s, || self.has_exited());
    }

    /// CPU time consumed, in platform time units, the slice in progress
    /// included (`calcru`): a thread alone on its CPU may not switch for
    /// as long as it runs.
    #[must_use]
    pub fn runtime(&self) -> u64 {
        let inner = self.inner.lock();
        let done = self.runtime.load(Ordering::Relaxed);
        if inner.state == State::Running && !self.idle {
            done + crate::platform().now().saturating_sub(inner.since)
        } else {
            done
        }
    }

    /// `user` and `sys`, a division of `total` microseconds of run time,
    /// made monotonic as `calcru1` makes them: with the run time grown,
    /// neither falls below what was last reported; with it a little
    /// behind (the clock steered, within 3 us or 1%), the last report
    /// stands.
    pub fn monotonic_times(&self, user: u64, sys: u64, total: u64) -> (u64, u64) {
        let mut r = self.reported.lock();
        let [ru, rs, rt] = *r;
        let (u, s, t) = if total >= rt {
            (user.max(ru), sys.max(rs), total)
        } else if total + 3 > rt || u128::from(total) * 101 > u128::from(rt) * 100 {
            (ru, rs, rt)
        } else {
            (user, sys, total)
        };
        *r = [u, s, t];
        (u, s)
    }

    /// Times the thread has been switched to.
    #[must_use]
    pub fn switches(&self) -> u64 {
        self.switches.load(Ordering::Relaxed)
    }

    /// Switches away because the thread slept and because it was
    /// preempted (`ru_nvcsw`, `ru_nivcsw`).
    #[must_use]
    pub fn context_switches(&self) -> (u64, u64) {
        (
            self.voluntary.load(Ordering::Relaxed),
            self.involuntary.load(Ordering::Relaxed),
        )
    }

    /// Counts one of `what` for the thread. Only the thread itself
    /// counts, so a load and a store do.
    pub fn tally(&self, what: Tally) {
        let n = &self.tallies[what as usize];
        n.store(n.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// What the thread has counted, indexed by [`Tally`].
    #[must_use]
    pub fn tallies(&self) -> [u64; Tally::COUNT] {
        core::array::from_fn(|i| self.tallies[i].load(Ordering::Relaxed))
    }

    /// Statistics-clock ticks charged to the thread: in user mode, in the
    /// kernel, and as an interrupt thread (see [`crate::stat_tick`]).
    #[must_use]
    pub fn stat_ticks(&self) -> [u64; 3] {
        [0, 1, 2].map(|i| self.stat_ticks[i].load(Ordering::Relaxed))
    }

    /// What the thread is doing, for process listings: its state, the
    /// sleep it is in, its priorities, and its recent CPU share.
    #[must_use]
    pub fn report(&self) -> Report {
        let now = crate::hz_now();
        let mut inner = self.inner.lock();
        let running = inner.state == State::Running;
        inner.pct.update(now, running);
        Report {
            state: inner.state,
            wmesg: inner.wmesg,
            wchan: inner.wchan,
            interruptible: inner.sintr,
            slept_at: inner.slept_at,
            priority: inner.priority,
            base: inner.base,
            user: inner.floor(),
            pctcpu: inner.pct.fraction(),
            cpu: inner.cpu,
            idle: self.idle,
        }
    }

    /// Where the thread's saved FPU state is (`hal::fpu`'s layout) and
    /// its size, if it has one: for a debugger to read or change while the
    /// thread is stopped. The state is there only while the thread is off
    /// CPU (switched out); it loads it from there as it next runs.
    ///
    /// # Safety
    /// The thread must be the caller, or be off CPU and stay off (stopped)
    /// while this runs: for a thread running on another CPU, the initial
    /// state written here races with that CPU's saving and loading of the
    /// same area.
    #[must_use]
    pub unsafe fn fpu_area(&self) -> Option<(*mut u8, usize)> {
        let f = self.fpu.as_ref()?;
        // A thread that has not loaded its state (a dropped one's is the
        // initial) has it in the area now, and leaves it there.
        // SAFETY: the caller or off CPU, by this function's contract.
        unsafe { crate::fpu::materialize(self) };
        Some((f.as_ptr(), f.layout.size()))
    }

    /// The thread's user thread registers (`hal::user::tls`, `tls2`) as
    /// it left the CPU.
    ///
    /// # Safety
    ///
    /// The thread must be off CPU, and stay off while this reads.
    #[must_use]
    pub unsafe fn user_tls(&self) -> [u64; 2] {
        // SAFETY: written only as the thread switches out; the caller
        // guarantees it is off CPU.
        unsafe { *self.tls.get() }
    }

    /// The hardware debug state set for the thread, if any.
    ///
    /// # Safety
    ///
    /// The thread must be off CPU and held there, or be the caller.
    #[must_use]
    pub unsafe fn debug_state(&self) -> Option<[u64; hal::user::DEBUG_WORDS]> {
        // SAFETY: by the contract no CPU writes it meanwhile.
        unsafe { (*self.debug.get()).as_deref().copied() }
    }

    /// Sets (or, with `None`, removes) the hardware debug state the thread runs with; it is
    /// loaded when the thread is next switched in. Use [`set_current_debug`] for the running
    /// thread, which also changes this CPU.
    ///
    /// # Safety
    ///
    /// The thread must be off CPU and held there.
    pub unsafe fn set_debug_state(&self, state: Option<Box<[u64; hal::user::DEBUG_WORDS]>>) {
        // SAFETY: by the contract nothing reads it meanwhile.
        unsafe { *self.debug.get() = state };
    }

    /// Asks for `bits` of work before the thread next returns to user mode
    /// (the kernel's return path checks [`Thread::ast_pending`]). Another
    /// CPU running the thread is not told; [`Thread::interrupt`] is.
    pub fn request_ast(&self, bits: u32) {
        self.ast.fetch_or(bits, Ordering::SeqCst);
    }

    /// Whether any work is pending for the return to user mode: one load,
    /// for the return path.
    #[must_use]
    pub fn ast_pending(&self) -> bool {
        self.ast.load(Ordering::Relaxed) != 0
    }

    /// Takes the pending work bits.
    pub fn take_ast(&self) -> u32 {
        self.ast.swap(0, Ordering::SeqCst)
    }

    /// Whether interruptible sleeps end at once (see [`Thread::interrupt`]).
    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::SeqCst)
    }

    /// Lets interruptible sleeps proceed again (the kernel found nothing
    /// left to interrupt for).
    pub fn clear_interrupted(&self) {
        self.interrupted.store(false, Ordering::SeqCst);
    }

    /// Sets `ast` bits for the thread's next return to user mode, and makes
    /// another CPU running it enter the kernel, without ending a sleep
    /// (FreeBSD's `sched_affinity`, which leaves a sleeping thread to
    /// choose its CPU when it wakes).
    pub fn poke(&self, ast: u32) {
        self.request_ast(ast);
        let (state, cpu) = {
            let inner = self.inner.lock();
            (inner.state, inner.cpu)
        };
        if state == State::Running && cpu != hal::cpu_id() {
            crate::platform().kick(cpu);
        }
    }

    /// Interrupts the thread (FreeBSD's `tdsignal` wakeup): sets `ast` bits
    /// and the interrupted flag, ends an interruptible sleep in progress,
    /// and makes another CPU running the thread enter the kernel, so the
    /// work is done before the thread next runs in user mode. Sleeps that
    /// cannot be interrupted are left alone.
    pub fn interrupt(self: &alloc::sync::Arc<Self>, ast: u32) {
        // SeqCst pairs with the sleeper's: it publishes `wchan` and then
        // checks the flag, and we set the flag and then read `wchan`, so
        // one of us sees the other.
        self.interrupted.store(true, Ordering::SeqCst);
        self.request_ast(ast);
        // The running thread itself: not asleep on any queue, and on this
        // CPU, so nothing to wake and nobody to kick.
        if core::ptr::eq(alloc::sync::Arc::as_ptr(self), crate::current_ref()) {
            return;
        }
        let woken = {
            let _abort = self.abort.lock();
            let q = self.wchan.load(Ordering::SeqCst);
            // SAFETY: a sleeper takes `abort` before leaving its sleep, so
            // the queue it published is alive while we hold it.
            unsafe { q.as_ref() }.and_then(|q| q.remove(self))
        };
        if let Some(t) = woken {
            crate::make_runnable(t);
            return;
        }
        let (state, cpu) = {
            let inner = self.inner.lock();
            (inner.state, inner.cpu)
        };
        if state == State::Running && cpu != hal::cpu_id() {
            crate::platform().kick(cpu);
        }
    }
}

impl fmt::Debug for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Thread")
            .field("tid", &self.tid)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}
