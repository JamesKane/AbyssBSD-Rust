// SPDX-License-Identifier: BSD-2-Clause
//! The page daemon (`vm_pageout`): keeps enough pages free that
//! allocations rarely have to reclaim for themselves.
//!
//! It sleeps until an allocation of object pages finds fewer than
//! `vmd_pageout_wakeup_thresh` pages free and wakes it
//! ([`wakeup`], `pagedaemon_wakeup`), or for a tenth of a second
//! (`VM_INACT_SCAN_RATE`), then frees clean file pages nothing maps until
//! `v_free_target` pages are free. With no swap and no inactive queue,
//! what it frees is what FreeBSD's inactive scan frees first: clean pages
//! of files, oldest objects first. Dirty pages are not its business: the
//! syncer and the writers' own dirty limit write them back
//! (`vfs::pagecache`), after which they are clean.
//!
//! Short of its target, it trims the heap's caches every ten seconds
//! (`vm_pageout_lowmem`'s `lowmem_period`), and drains them past
//! `v_free_severe`.
//!
//! Behavior reference: sys/vm/vm_pageout.c (`vm_pageout_worker`,
//! `pagedaemon_wakeup`, `vm_pageout_lowmem`).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use sched::Sleepable;

use super::{free_count, thresholds};

/// The daemon is running or has been woken (`vmd_pageout_wanted`): wakers
/// that find it set do not wake it again.
static WANTED: AtomicBool = AtomicBool::new(false);
/// Where the daemon sleeps.
static QUEUE: sched::WaitQueue = sched::WaitQueue::new();

/// `v_pdwakeups`: times the daemon was woken (not timed out).
pub(crate) static PDWAKEUPS: AtomicU64 = AtomicU64::new(0);
/// `v_pdpages`: pages the daemon looked at.
pub(crate) static PDPAGES: AtomicU64 = AtomicU64::new(0);
/// `v_dfree`: pages the daemon freed.
pub(crate) static DFREE: AtomicU64 = AtomicU64::new(0);
/// `v_pdshortfalls`: passes that ended short of the target.
pub(crate) static PDSHORTFALLS: AtomicU64 = AtomicU64::new(0);

/// How long the daemon sleeps between looks (`hz / VM_INACT_SCAN_RATE`).
const SCAN_PERIOD_NS: u64 = 100_000_000;
/// The pause after a pass that aged pages and did not free enough.
const AGE_PAUSE_NS: u64 = 2_000_000;
/// How often it trims the heap's caches while short
/// (`vm.lowmem_period`).
const LOWMEM_PERIOD_NS: u64 = 10_000_000_000;

/// Whether free pages are low enough to want the daemon
/// (`vm_paging_needed`).
pub(crate) fn needed() -> bool {
    thresholds().paging_needed(free_count())
}

/// Whether taking `pages` more would leave the daemon wanted.
pub(crate) fn needed_after(pages: u64) -> bool {
    thresholds().paging_needed(free_count().saturating_sub(pages))
}

/// Free memory is below `v_free_min` (`vm_paging_min`).
pub(crate) fn tight() -> bool {
    thresholds().below_min(free_count())
}

/// Wakes the daemon unless it is already running or woken
/// (`pagedaemon_wakeup`). From thread context, outside the scheduler.
pub(crate) fn wakeup() {
    if !WANTED.swap(true, Ordering::SeqCst) {
        QUEUE.wake_one();
    }
}

/// The daemon's thread, which never waits for itself.
static DAEMON: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The daemon exists, so waiting for it can end.
static STARTED: AtomicBool = AtomicBool::new(false);

/// Waits for the page daemon for a heap allocation that found no block
/// (FreeBSD's `M_WAITOK` in `vm_wait`), if this context may sleep: in a
/// thread, with interrupts and preemption enabled. A few passes, then it
/// gives up, since the caller may hold a lock the daemon needs (a map's).
/// Returns whether a pass freed anything.
pub(crate) fn wait_for_heap() -> bool {
    if !STARTED.load(Ordering::Acquire) || sched::preemption_disabled() {
        return false;
    }
    // The daemon cannot wait for itself.
    if DAEMON.load(Ordering::Relaxed) == core::ptr::from_ref(&*sched::current()) as usize {
        return false;
    }
    let saved = hal::irq::disable();
    let enabled = hal::irq::were_enabled(&saved);
    hal::irq::restore(saved);
    if !enabled {
        return false;
    }
    // SAFETY: a thread with interrupts and preemption enabled may sleep.
    let s = unsafe { Sleepable::assume() };
    // A block of pages in a row is what the heap wants, and pages free but
    // scattered do not make one: only a pass that frees pages is progress.
    for _ in 0..3 {
        if pass(&s) {
            return true;
        }
    }
    false
}

/// Starts the daemon.
pub(crate) fn start() {
    STARTED.store(true, Ordering::Release);
    if sched::Builder::new("pagedaemon")
        .priority(sched::Priority::KERNEL)
        .spawn(daemon)
        .is_err()
    {
        kprintln!("vm: no page daemon (out of memory)");
    }
}

fn daemon(s: &Sleepable) {
    DAEMON.store(
        core::ptr::from_ref(&*sched::current()) as usize,
        Ordering::Relaxed,
    );
    let mut target_met = true;
    let mut aged_last = false;
    // The write buffer for swapping, made now, while memory is to be had:
    // the daemon is what makes it when it is not.
    let mut swap_buf = alloc::vec![0u8; SWAP_RUN * 4096];
    let mut stuck = 0;
    let mut last_lowmem: Option<u64> = None;
    loop {
        // Cleared before the limits are looked at, so a waker that
        // crosses them meanwhile sees it clear and wakes us.
        WANTED.store(false, Ordering::SeqCst);
        STAGE.store(1, Ordering::Relaxed);
        if needed() {
            // Short: look again soon, after a pause if the last pass
            // could not free enough; a short one if it only aged pages,
            // so that what it ages has time to be used again, and the
            // threads it keeps from the maps' locks run.
            if !target_met {
                crate::time::sleep_ns(s, SCAN_PERIOD_NS);
            } else if aged_last {
                crate::time::sleep_ns(s, AGE_PAUSE_NS);
            }
        } else if crate::time::wait_timeout(
            s,
            &QUEUE,
            || WANTED.load(Ordering::SeqCst),
            SCAN_PERIOD_NS,
        ) {
            PDWAKEUPS.fetch_add(1, Ordering::Relaxed);
        }
        WANTED.store(true, Ordering::SeqCst);
        STAGE.store(3, Ordering::Relaxed);
        let t = thresholds();
        if t.paging_needed(free_count()) {
            // Reservations' unused frames go back before any page is
            // looked for (`vm_reserv_reclaim_inactive`).
            let broke =
                vm::object::reserv::reclaim(&super::space::KernelPages, t.shortage(free_count()));
            if broke > 0 {
                DFREE.fetch_add(broke, Ordering::Relaxed);
                WORKED.fetch_add(broke, Ordering::Relaxed);
            }
        }
        let free = free_count();
        if !t.paging_needed(free) {
            target_met = true;
            finish_pass();
            continue;
        }
        let shortage = t.shortage(free);
        let now = crate::time::now_ns();
        if last_lowmem.is_none_or(|l| now.saturating_sub(l) >= LOWMEM_PERIOD_NS) {
            last_lowmem = Some(now);
            super::heap_trim();
        }
        let want = usize::try_from(shortage).unwrap_or(usize::MAX);
        let r = vm::object::reclaim_clean_counted(want);
        PDPAGES.fetch_add(r.scanned as u64, Ordering::Relaxed);
        DFREE.fetch_add(r.freed as u64, Ordering::Relaxed);
        let mut freed = r.freed;
        let mut aged = 0;
        if freed < want {
            // Dirty pages of files that are short of memory go to the disk
            // first, to be freed on a later pass (the laundry).
            STAGE.store(4, Ordering::Relaxed);
            let started = vm::object::launder(want - freed);
            LAUNDERED.fetch_add(started as u64, Ordering::Relaxed);
            WORKED.fetch_add(started as u64, Ordering::Relaxed);
            STAGE.store(5, Ordering::Relaxed);
            let (mapped, looked) = reclaim_mapped(s, want - freed);
            PDPAGES.fetch_add(looked as u64, Ordering::Relaxed);
            DFREE.fetch_add(mapped as u64, Ordering::Relaxed);
            freed += mapped;
            aged = looked - mapped.min(looked);
        }
        if freed < want {
            // Anonymous memory goes to the swap devices, if there are any.
            STAGE.store(6, Ordering::Relaxed);
            let (out, looked) = reclaim_anon(s, want - freed, &mut swap_buf);
            PDPAGES.fetch_add(looked as u64, Ordering::Relaxed);
            DFREE.fetch_add(out as u64, Ordering::Relaxed);
            freed += out;
            aged += looked - out.min(looked);
        }
        // Aged pages are freed by a later pass: a pass that aged any is
        // work, to a thread that waits for memory.
        WORKED.fetch_add((freed + aged) as u64, Ordering::Relaxed);
        // Pages aged this pass are freed by the next: no pause between.
        target_met = freed as u64 >= shortage || aged > 0;
        aged_last = aged > 0 && (freed as u64) < shortage;
        // Nothing freed or aged, no swap left, and still short: the
        // machine is out of memory (`vm_pageout_oom`'s test), after a few
        // such passes in a row.
        // No swap left and short: aging memory that has nowhere to go is no work, and a pass that
        // frees little of what it needs is as stuck as one that frees none (`vm_pageout_oom`'s
        // caller counts passes that make no headway).
        if (freed as u64) * 8 < shortage && t.severe(free_count()) && !swap_has_room() {
            stuck += 1;
            if stuck >= OOM_PASSES {
                stuck = 0;
                oom_kill();
            }
        } else {
            stuck = 0;
        }
        if (freed as u64) < shortage {
            PDSHORTFALLS.fetch_add(1, Ordering::Relaxed);
            if t.severe(free_count()) {
                super::heap_reclaim();
            }
        }
        // What it freed went to this CPU's page cache first.
        STAGE.store(7, Ordering::Relaxed);
        super::drain_page_cache();
        finish_pass();
    }
}

/// Passes the daemon has finished (`vm_pageout_pages_needed`'s wakeups
/// to the threads waiting for it).
static PASSES: AtomicU64 = AtomicU64::new(0);
/// Where threads wait for the daemon to finish a pass.
static DONE: sched::WaitQueue = sched::WaitQueue::new();

/// Where the daemon is (for a hang's NMI report): 1 top of loop, 2 waiting,
/// 3 clean, 4 laundry, 5 mapped, 6 anonymous, 7 end of pass.
pub(crate) static STAGE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// What the NMI report says of the daemon.
pub(crate) fn debug_state() {
    let d = DAEMON.load(Ordering::Relaxed);
    if d != 0 {
        // SAFETY: set from `sched::current()` of the daemon, which never exits.
        let t = unsafe { &*(d as *const sched::Thread) };
        let r = t.report();
        kprintln!(
            "  pagedaemon {:?} wmesg {:?} stage {} passes {} dfree {} wanted {} free {} needed {}\n",
            r.state,
            r.wmesg,
            STAGE.load(Ordering::Relaxed),
            PASSES.load(Ordering::Relaxed),
            DFREE.load(Ordering::Relaxed),
            WANTED.load(Ordering::Relaxed),
            free_count(),
            needed()
        );
    }
}

fn finish_pass() {
    PASSES.fetch_add(1, Ordering::SeqCst);
    DONE.wake_all();
}

/// Wakes the page daemon and waits for it to finish a pass (`vm_wait`):
/// for a thread that found no page and holds no lock a sleep may not
/// hold. Returns whether the pass freed any page; `false` after a few of
/// those means nothing more can be freed.
pub(crate) fn wait_for_memory(s: &Sleepable) -> bool {
    // Pages sent to the disk are on their way: the pass that started them
    // is progress, though they are freed on a later one.
    let worked = WORKED.load(Ordering::Relaxed);
    if pass(s) || WORKED.load(Ordering::Relaxed) != worked || !needed() {
        return true;
    }
    // Nothing freed, none newly sent: what is on its way to the disk takes
    // time to arrive, and the passes between are quick. A pause makes
    // twenty such waits as long as a transfer takes, not a few milliseconds.
    crate::time::sleep_ns(s, WRITE_PAUSE_NS);
    false
}

/// The pause after a wait that saw no progress.
const WRITE_PAUSE_NS: u64 = 50_000_000;

/// Pages the daemon has freed, aged, or started writing back.
static WORKED: AtomicU64 = AtomicU64::new(0);

/// Pages the daemon has started writing back (the laundry).
static LAUNDERED: AtomicU64 = AtomicU64::new(0);

/// Wakes the daemon and waits for one pass; whether it freed any page.
fn pass(s: &Sleepable) -> bool {
    let freed = DFREE.load(Ordering::Relaxed);
    let pass = PASSES.load(Ordering::SeqCst);
    wakeup();
    crate::time::wait_timeout(s, &DONE, || PASSES.load(Ordering::SeqCst) != pass, WAIT_NS);
    DFREE.load(Ordering::Relaxed) != freed
}

/// The longest a thread waits for one pass.
const WAIT_NS: u64 = 1_000_000_000;

/// Clean file pages a pass looks at in mapped objects at a time.
const MAPPED_BATCH: usize = 256;

/// Frees up to `want` clean pages of files that processes map, which
/// [`vm::object::reclaim_clean`] must leave, in two looks as FreeBSD's
/// active and inactive queues give: pages aged on an earlier pass (their
/// mappings' referenced bits cleared then) that no one has used since are
/// taken out of their objects, every mapping of them removed
/// (`pmap_remove_all`), and freed; a process that touches one again faults
/// it back in from the file. Pages used since stay (and are aged no more).
/// If that falls short, a budget of pages not yet aged have their bits
/// cleared now (`pmap_ts_referenced`), to be looked at again next pass.
/// Returns how many it freed and how many pages it looked at.
fn reclaim_mapped(s: &Sleepable, want: usize) -> (usize, usize) {
    use super::space::AddressSpace;
    use vm::object::Pick;
    AddressSpace::reap(s);
    let mut freed = 0;
    let mut looked = 0;
    for _ in 0..AGED_BATCHES {
        if freed >= want {
            break;
        }
        let mut batch = alloc::vec::Vec::with_capacity(MAPPED_BATCH);
        vm::object::pick_mapped_clean(MAPPED_BATCH.min(want - freed), &mut batch, Pick::Aged);
        if batch.is_empty() {
            break;
        }
        looked += batch.len();
        AddressSpace::order_victims(&mut batch);
        let hot = AddressSpace::age_all(s, &batch);
        let (mut used, mut cold) = (alloc::vec::Vec::new(), alloc::vec::Vec::new());
        for (e, hot) in batch.into_iter().zip(hot) {
            if hot { used.push(e) } else { cold.push(e) }
        }
        vm::object::refreshed(&used);
        let mut taken = vm::object::take_chosen(cold);
        if taken.is_empty() {
            continue;
        }
        AddressSpace::order_victims(&mut taken);
        AddressSpace::revoke_all(s, &taken);
        freed += taken.len();
        for page in taken {
            page.free();
        }
    }
    if freed < want {
        for _ in 0..FRESH_BATCHES {
            let mut batch = alloc::vec::Vec::with_capacity(MAPPED_BATCH);
            vm::object::pick_mapped_clean(MAPPED_BATCH, &mut batch, Pick::Fresh);
            if batch.is_empty() {
                break;
            }
            looked += batch.len();
            AddressSpace::order_victims(&mut batch);
            let _ = AddressSpace::age_all(s, &batch);
        }
    }
    (freed, looked)
}

/// Pages written to swap in one transfer.
const SWAP_RUN: usize = 16;

/// Batches of aged pages a pass looks at, and of fresh pages it ages.
const AGED_BATCHES: usize = 64;
const FRESH_BATCHES: usize = 128;

/// Swaps out up to `want` pages of anonymous memory, in the same two looks:
/// pages aged on an earlier pass and unused since have their mappings
/// removed (`pmap_remove_all`), are written to a swap slot, and are freed;
/// used ones stay; pages not yet aged have their referenced bits cleared
/// now. Returns how many it freed and how many it looked at. Nothing with
/// no swap device with a free slot.
fn reclaim_anon(s: &Sleepable, want: usize, bytes: &mut [u8]) -> (usize, usize) {
    use super::space::AddressSpace;
    use vm::object::Pick;
    if crate::swap::devices() == 0 {
        return (0, 0);
    }
    let mut freed = 0;
    let mut looked = 0;
    for _ in 0..AGED_BATCHES {
        if freed >= want {
            break;
        }
        let mut batch = alloc::vec::Vec::with_capacity(MAPPED_BATCH);
        vm::object::pick_anon(MAPPED_BATCH.min(want - freed), &mut batch, Pick::Aged);
        if batch.is_empty() {
            break;
        }
        looked += batch.len();
        AddressSpace::order_victims(&mut batch);
        let hot = AddressSpace::age_all(s, &batch);
        let (mut used, mut cold) = (alloc::vec::Vec::new(), alloc::vec::Vec::new());
        for (e, hot) in batch.into_iter().zip(hot) {
            if hot { used.push(e) } else { cold.push(e) }
        }
        vm::object::anon_used(&used);
        AddressSpace::revoke_all(s, &cold);
        // What swap still holds from before goes with no write.
        cold.retain(|page| {
            let clean = vm::object::swap_out_clean(page);
            freed += usize::from(clean);
            !clean
        });
        // Out of slots: those that pages in memory hold are given up.
        if !cold.is_empty() && !swap_has_room() {
            vm::object::swap_forget_copies();
        }
        // In runs, each written in one transfer to slots in a row
        // (`swp_pager_putpages` clusters the same way).
        // Short of memory, one page at a time: the disk layer copies a
        // transfer into a block of its own, which a heap with no memory to
        // spare cannot give in one piece.
        let run_len = if super::thresholds().below_min(super::free_count()) {
            1
        } else {
            SWAP_RUN
        };
        for run in cold.chunks(run_len) {
            // A thread waiting for memory sees each run's pages freed as progress, not only the
            // pass's end (a slow disk makes a pass last many seconds).
            WORKED.fetch_add(1, Ordering::Relaxed);
            let (slot, n) = match vm::object::swap_slot_run(run.len()) {
                Some(slot) => (slot, run.len()),
                None => match vm::object::swap_slot() {
                    Some(slot) => (slot, 1),
                    None => {
                        for page in run {
                            vm::object::swap_out_done(page, None);
                        }
                        continue;
                    }
                },
            };
            let (now, later) = run.split_at(n);
            for (k, page) in now.iter().enumerate() {
                vm::object::read_for_swap(page, &mut bytes[k * 4096..(k + 1) * 4096]);
            }
            let ok = vm::object::swap_write(slot, &bytes[..n * 4096]).is_ok();
            for (k, page) in now.iter().enumerate() {
                if ok {
                    freed += usize::from(vm::object::swap_out_done(page, Some(slot + k as u64)));
                } else {
                    vm::object::swap_free(slot + k as u64);
                    vm::object::swap_out_done(page, None);
                }
            }
            // What did not fit in a run of that size goes alone.
            for page in later {
                let Some(slot) = vm::object::swap_slot() else {
                    vm::object::swap_out_done(page, None);
                    continue;
                };
                vm::object::read_for_swap(page, &mut bytes[..4096]);
                if vm::object::swap_write(slot, &bytes[..4096]).is_ok() {
                    freed += usize::from(vm::object::swap_out_done(page, Some(slot)));
                } else {
                    vm::object::swap_free(slot);
                    vm::object::swap_out_done(page, None);
                }
            }
        }
    }
    if freed < want {
        for _ in 0..FRESH_BATCHES {
            let mut batch = alloc::vec::Vec::with_capacity(MAPPED_BATCH);
            vm::object::pick_anon(MAPPED_BATCH, &mut batch, Pick::Fresh);
            if batch.is_empty() {
                break;
            }
            looked += batch.len();
            AddressSpace::order_victims(&mut batch);
            let _ = AddressSpace::age_all(s, &batch);
        }
    }
    (freed, looked)
}

/// Passes in a row that find no memory and no swap before a process is
/// killed.
const OOM_PASSES: u32 = 2;

/// Whether some swap device has a free slot.
fn swap_has_room() -> bool {
    crate::swap::has_room()
}

/// Kills the process using the most memory (`vm_pageout_oom`): the pages it has on swap and the
/// ones resident. Not init, not a zombie, not a process with nothing mapped. A process whose map
/// is busy is counted by its resident pages alone, as FreeBSD skips one it cannot lock.
fn oom_kill() {
    use abi::signal::{SIGKILL, Siginfo, code::SI_KERNEL};
    let range = addr::VirtAddr::new(0)..addr::VirtAddr::new(1 << 47);
    let mut worst: Option<(u64, alloc::sync::Arc<crate::proc::Process>)> = None;
    for p in crate::proc::all() {
        if p.pid() <= crate::proc::INIT || p.is_zombie() {
            continue;
        }
        let pages = p.space().resident(range.clone());
        let pages = pages + p.space().swapped().unwrap_or(0);
        if pages > 0 && worst.as_ref().is_none_or(|(w, _)| pages > *w) {
            worst = Some((pages, p));
        }
    }
    let Some((pages, p)) = worst else {
        return;
    };
    // The same victim again, while its death is on its way, is the same kill.
    static LAST_PID: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);
    static LAST_AT: AtomicU64 = AtomicU64::new(0);
    let now = crate::time::now_ns();
    if LAST_PID.load(Ordering::Relaxed) == p.pid()
        && now.saturating_sub(LAST_AT.load(Ordering::Relaxed)) < 3_000_000_000
    {
        return;
    }
    LAST_PID.store(p.pid(), Ordering::Relaxed);
    LAST_AT.store(now, Ordering::Relaxed);
    kprintln!(
        "pid {} ({}), jid 0, uid {}: out of swap space; killed ({} pages)",
        p.pid(),
        p.with_comm(|c| alloc::string::String::from_utf8_lossy(c).into_owned()),
        p.cred().ruid,
        pages
    );
    let info = Siginfo {
        si_signo: SIGKILL.cast_signed(),
        si_code: SI_KERNEL,
        ..Siginfo::default()
    };
    let _ = crate::signal::post(&p, info);
}
