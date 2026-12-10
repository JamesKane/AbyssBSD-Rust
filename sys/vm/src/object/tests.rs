// SPDX-License-Identifier: BSD-2-Clause
//! Writing back an object with many dirty pages: no allocation may grow
//! with how many there are (the kernel heap needs contiguous pages for a
//! large one, which short memory does not have).

extern crate std;

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};

use allocwatch::{Watched, refusing_past, watch};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{IoBuf, Object, PageIndex, PageOps, Pager, PagerError, reserv};
use crate::Pfn;

#[global_allocator]
static ALLOCATOR: Watched = Watched;

/// Page frames with no memory behind them: only their numbers. With
/// `fixed`, each says it has a place, so write-back lends it uncopied
/// (nothing here reads through the pointer).
struct Frames {
    next: AtomicU64,
    fixed: bool,
}

impl Frames {
    fn leak(fixed: bool) -> &'static Self {
        Box::leak(Box::new(Self {
            next: AtomicU64::new(1),
            fixed,
        }))
    }

    fn take(&self) -> Option<Pfn> {
        Some(Pfn(self.next.fetch_add(1, Ordering::Relaxed)))
    }
}

// SAFETY: with `fixed` set, `page_ptr` returns an address that is not
// a page's: the tests that set it only count and compare what is lent,
// and none reads or writes through it.
unsafe impl PageOps for Frames {
    fn unmap(&self, _s: &sched::Sleepable, _cut: &[crate::object::Evicted]) {}

    fn alloc_zeroed(&self) -> Option<Pfn> {
        self.take()
    }

    fn alloc_copy(&self, _from: Pfn) -> Option<Pfn> {
        self.take()
    }

    fn alloc_filled(&self, _fill: &mut dyn FnMut(&mut [u8])) -> Option<Pfn> {
        self.take()
    }

    fn free(&self, _pfn: Pfn) {}

    fn access(&self, _pfn: Pfn, f: &mut dyn FnMut(crate::object::PageBytes<'_>)) {
        f(crate::object::PageBytes::over(&mut [0; 4096]));
    }

    fn page_ptr(&self, _pfn: Pfn) -> Option<core::ptr::NonNull<u8>> {
        self.fixed.then(core::ptr::NonNull::dangling)
    }
}

/// What a [`Recorder`] was asked to write.
#[derive(Default)]
struct Written {
    /// How often each page was written.
    times: BTreeMap<PageIndex, u32>,
    /// Each transfer's first page and length.
    runs: BTreeMap<PageIndex, usize>,
    /// Their first pages, in the order they went (a list: no large
    /// request of the pager's own).
    order: std::collections::LinkedList<PageIndex>,
}

impl Written {
    fn note(&mut self, first: PageIndex, pages: usize) {
        for i in (first..).take(pages) {
            *self.times.entry(i).or_default() += 1;
        }
        self.runs.insert(first, pages);
        self.order.push_back(first);
    }
}

/// A pager that writes nowhere and remembers what it was asked.
struct Recorder {
    max_run: PageIndex,
    block: PageIndex,
    /// A transfer holding this page fails.
    bad: Option<PageIndex>,
    written: Mutex<Written>,
    /// Run once, during the first transfer.
    during: Mutex<Option<During>>,
}

type During = Box<dyn FnOnce() + Send>;

impl Recorder {
    fn new(max_run: PageIndex, block: PageIndex, bad: Option<PageIndex>) -> Arc<Self> {
        Arc::new(Self {
            max_run,
            block,
            bad,
            written: Mutex::default(),
            during: Mutex::default(),
        })
    }

    fn put(&self, first: PageIndex, pages: usize) -> Result<(), PagerError> {
        let during = self.during.lock().unwrap().take();
        if let Some(during) = during {
            during();
        }
        if self
            .bad
            .is_some_and(|b| (first..first + pages as u64).contains(&b))
        {
            return Err(PagerError);
        }
        self.written.lock().unwrap().note(first, pages);
        Ok(())
    }
}

impl Pager for Recorder {
    fn size(&self) -> PageIndex {
        1 << 30
    }

    fn fill(&self, _index: PageIndex, _page: &mut [u8]) -> Result<(), PagerError> {
        Ok(())
    }

    fn max_run(&self) -> PageIndex {
        self.max_run
    }

    fn block_pages(&self) -> PageIndex {
        self.block
    }

    fn writes_back(&self) -> bool {
        true
    }

    fn write_back(&self, index: PageIndex, _page: &[u8]) -> Result<(), PagerError> {
        self.put(index, 1)
    }

    fn write_back_run(&self, index: PageIndex, buf: &[u8]) -> Result<(), PagerError> {
        self.put(index, buf.len() / 4096)
    }

    fn start_write_back_run(
        &self,
        index: PageIndex,
        buf: IoBuf,
        _object: Weak<Object>,
    ) -> Result<(), IoBuf> {
        match self.put(index, buf.len() / 4096) {
            Ok(()) => Ok(()),
            Err(PagerError) => Err(buf),
        }
    }
}

const MANY: PageIndex = 100_000;

/// An object of `pager`'s with pages `first..first + n` dirty.
fn dirty(
    frames: &'static Frames,
    pager: &Arc<Recorder>,
    first: PageIndex,
    n: PageIndex,
) -> Arc<Object> {
    let o = Object::with_pager(frames, Arc::clone(pager) as Arc<dyn Pager>);
    for i in first..first + n {
        o.page_for_overwrite(i).unwrap();
        o.mark_dirty(i);
    }
    assert_eq!(o.dirty_pages() as u64, n);
    o
}

fn sleeper() -> sched::Sleepable {
    // SAFETY: a host test thread may sleep.
    unsafe { sched::Sleepable::assume() }
}

/// Most a write-back of many pages may ask for at once. A list of all of
/// them would be 1.6 MB.
const MOST: usize = 64 * 1024;

#[test]
fn sync_of_many_pages_makes_no_large_request() {
    let pager = Recorder::new(8, 1, Some(70_001));
    let o = dirty(Frames::leak(false), &pager, 0, MANY);
    // A shared mapping writes every thousandth page: written, and dirty
    // still.
    for i in (0..MANY).step_by(1000) {
        o.mark_mapped_writable(i);
    }
    let mut result = Ok(());
    let largest = watch(|| result = o.sync(0, u64::MAX));
    assert_eq!(result, Err(PagerError));
    assert!(largest <= MOST, "asked for {largest} bytes");
    let w = pager.written.lock().unwrap();
    // Every page once, but the failed transfer's, which are dirty again.
    let failed = 70_000..70_008;
    for i in 0..MANY {
        let want = u32::from(!failed.contains(&i));
        assert_eq!(w.times.get(&i).copied().unwrap_or(0), want, "page {i}");
        assert_eq!(
            o.is_dirty(i),
            failed.contains(&i) || i % 1000 == 0,
            "page {i}"
        );
    }
}

#[test]
fn start_sync_of_many_pages_makes_no_large_request() {
    let pager = Recorder::new(256, 1, None);
    let o = dirty(Frames::leak(true), &pager, 0, MANY);
    let largest = watch(|| o.start_sync(0, u64::MAX));
    assert!(largest <= MOST, "asked for {largest} bytes");
    assert_eq!(o.dirty_pages(), 0);
    let w = pager.written.lock().unwrap();
    assert_eq!(w.times.len() as u64, MANY);
    assert!(w.times.values().all(|&n| n == 1));
}

/// A long dirty run goes in whole transfers, each ending where a block
/// does, wherever the run begins; a cluster of the largest size that
/// begins on a block goes whole.
#[test]
fn pieces_end_on_blocks() {
    for (first, n) in [(0, 1024), (8, 256), (8, 1024), (3, 1000)] {
        let pager = Recorder::new(256, 8, None);
        let o = dirty(Frames::leak(true), &pager, first, n);
        o.start_sync(0, u64::MAX);
        let w = pager.written.lock().unwrap();
        let mut at = first;
        for (&start, &len) in &w.runs {
            assert_eq!(start, at, "from {first}: {:?}", w.runs);
            at += len as u64;
            assert!(at == first + n || at % 8 == 0, "from {first}: {:?}", w.runs);
            assert!(len <= 256);
        }
        assert_eq!(at, first + n);
        assert!(
            w.runs.len() as u64 <= n.div_ceil(256) + 1,
            "from {first}: {:?}",
            w.runs
        );
        if first % 8 == 0 && n == 256 {
            assert_eq!(w.runs.len(), 1);
        }
    }
}

/// With no memory for the copy of a run, its pages go one at a time.
#[test]
fn sync_without_room_for_a_copy_writes_page_by_page() {
    let pager = Recorder::new(256, 1, None);
    let o = dirty(Frames::leak(false), &pager, 0, 1024);
    let mut result = Err(PagerError);
    refusing_past(MOST, || result = o.sync(0, u64::MAX));
    assert_eq!(result, Ok(()));
    assert_eq!(o.dirty_pages(), 0);
    let w = pager.written.lock().unwrap();
    assert_eq!(w.times.len(), 1024);
    assert!(w.times.values().all(|&n| n == 1));
}

/// Cutting an object something else holds gives back the pages past the
/// cut, however many, a batch at a time.
#[test]
fn truncating_a_held_object_makes_no_large_request() {
    let pager = Recorder::new(256, 1, None);
    let frames = Frames::leak(false);
    let o = dirty(frames, &pager, 0, MANY);
    let held = Arc::clone(&o);
    let largest = watch(|| o.truncate(&sleeper(), 100));
    assert!(largest <= MOST, "asked for {largest} bytes");
    assert_eq!(held.resident(), 100);
    assert_eq!(held.dirty_pages(), 100);
}

/// A write-back that arrives while a `sync` walks the object, as the
/// pager's own does when it is out of space, leaves what the walk has yet
/// to reach to it: two taking turns would have their blocks allocated in
/// turns. It does not wait, and what lies outside the walk goes.
#[test]
fn a_second_writer_back_leaves_a_walk_its_pages() {
    let pager = Recorder::new(256, 1, None);
    let o = dirty(Frames::leak(true), &pager, 0, 1024);
    let nested = Arc::clone(&o);
    *pager.during.lock().unwrap() = Some(Box::new(move || {
        // Appended since the walk began: not its to write.
        nested.page_for_overwrite(5000).unwrap();
        nested.mark_dirty(5000);
        nested.sync(0, u64::MAX).unwrap();
        nested.start_sync(0, u64::MAX);
    }));
    o.sync(0, u64::MAX).unwrap();
    assert!(
        pager
            .written
            .lock()
            .unwrap()
            .order
            .iter()
            .eq(&[5000, 0, 256, 512, 768])
    );
    assert_eq!(o.dirty_pages(), 0);
    // The walk is over: its range is anyone's again.
    o.mark_dirty(900);
    o.start_sync(0, u64::MAX);
    assert_eq!(pager.written.lock().unwrap().times[&900], 2);
}

/// The same from another thread, with the walk held in its first transfer.
#[test]
fn another_thread_leaves_a_walk_its_pages() {
    let pager = Recorder::new(256, 1, None);
    let o = dirty(Frames::leak(true), &pager, 0, 1024);
    let (inside, entered) = std::sync::mpsc::channel();
    let (go, held) = std::sync::mpsc::channel::<()>();
    *pager.during.lock().unwrap() = Some(Box::new(move || {
        inside.send(()).unwrap();
        held.recv().unwrap();
    }));
    let walker = Arc::clone(&o);
    let walk = std::thread::spawn(move || walker.sync(0, u64::MAX));
    entered.recv().unwrap();
    o.sync(0, u64::MAX).unwrap();
    o.start_sync(0, u64::MAX);
    assert!(pager.written.lock().unwrap().order.is_empty());
    go.send(()).unwrap();
    walk.join().unwrap().unwrap();
    assert!(
        pager
            .written
            .lock()
            .unwrap()
            .order
            .iter()
            .eq(&[0, 256, 512, 768])
    );
}

/// A walk is under way until its last transfer is done, though its claim
/// has no page left to take: what `fsync` waits for after a `sync` passed
/// over the pages of the walk it overlapped.
#[test]
fn a_walk_is_under_way_until_its_writes_are_done() {
    let pager = Recorder::new(256, 1, None);
    let o = dirty(Frames::leak(true), &pager, 0, 256);
    let (inside, entered) = std::sync::mpsc::channel();
    let (go, held) = std::sync::mpsc::channel::<()>();
    *pager.during.lock().unwrap() = Some(Box::new(move || {
        inside.send(()).unwrap();
        held.recv().unwrap();
    }));
    let walker = Arc::clone(&o);
    let walk = std::thread::spawn(move || walker.sync(0, u64::MAX));
    entered.recv().unwrap();
    // Every page is taken, and the walk is still under way.
    assert_eq!(o.dirty_pages(), 0);
    assert!(o.walking_before(1));
    assert!(!o.walking_before(0));
    go.send(()).unwrap();
    walk.join().unwrap().unwrap();
    assert!(!o.walking_before(1));
}

/// The clean pages of a file that a map entry holds can be taken out for
/// the page daemon; written ones, and a file nothing maps, cannot.
#[test]
fn clean_pages_of_a_mapped_file_can_be_taken() {
    let pager = Recorder::new(8, 1, None);
    let o = dirty(Frames::leak(false), &pager, 0, 8);
    // Four are written back, four stay dirty.
    o.sync(0, 4).unwrap();
    assert_eq!(o.dirty_pages(), 4);
    let mine = |out: &[super::Evicted]| {
        out.iter()
            .filter(|e| Arc::ptr_eq(&e.object, &o))
            .map(|e| e.index)
            .collect::<std::vec::Vec<_>>()
    };
    // The page daemon's own reference, as `take_mapped_clean`'s upgrade.
    let daemon = Arc::clone(&o);
    // Nothing maps it: not its case.
    let mut out = std::vec::Vec::new();
    daemon.take_clean_mapped(64, &mut out, super::Pick::Take);
    assert!(mine(&out).is_empty());
    // A map entry holds it too.
    let entry = super::Held::new(Arc::clone(&o));
    let mut out = std::vec::Vec::new();
    daemon.take_clean_mapped(2, &mut out, super::Pick::Take);
    assert_eq!(mine(&out), [0, 1]);
    // The next pass goes on from there, and never takes a written page.
    let mut more = std::vec::Vec::new();
    daemon.take_clean_mapped(64, &mut more, super::Pick::Take);
    assert_eq!(mine(&more), [2, 3]);
    assert_eq!(o.dirty_pages(), 4);
    assert!(o.resident_page(0).is_none() && o.resident_page(5).is_some());
    // A transfer under way keeps its pages.
    o.sync(4, 8).unwrap();
    let io = o.io();
    let mut none = std::vec::Vec::new();
    daemon.take_clean_mapped(64, &mut none, super::Pick::Take);
    assert!(none.is_empty());
    drop(io);
    drop(entry);
}

type Slots = BTreeMap<u64, std::boxed::Box<[u8; 4096]>>;

/// Frames that keep their bytes, and a swap space in memory, for pages that
/// leave an anonymous object and come back.
struct Memory {
    pages: Mutex<BTreeMap<u64, std::boxed::Box<[u8; 4096]>>>,
    next: AtomicU64,
    swap: Mutex<(Slots, u64)>,
    /// Each run read back: its first slot and pages.
    reads: Mutex<std::vec::Vec<(u64, usize)>>,
    reserved: Mutex<std::collections::BTreeSet<u64>>,
    /// Hands out blocks for reservations.
    blocks: std::sync::atomic::AtomicBool,
    table: std::sync::OnceLock<reserv::Table>,
    spare: Mutex<std::vec::Vec<u64>>,
    /// Blocks handed out and neither split nor released.
    whole: Mutex<std::collections::BTreeSet<u64>>,
}

impl Memory {
    fn leak() -> &'static Self {
        Box::leak(Box::new(Self {
            pages: Mutex::default(),
            next: AtomicU64::new(1),
            swap: Mutex::default(),
            reads: Mutex::default(),
            reserved: Mutex::default(),
            blocks: std::sync::atomic::AtomicBool::new(false),
            table: std::sync::OnceLock::new(),
            spare: Mutex::default(),
            whole: Mutex::default(),
        }))
    }

    /// Unused reserved frames.
    fn reserved(&self) -> usize {
        self.reserved.lock().unwrap().len()
    }

    fn make(&self, f: impl FnOnce(&mut [u8; 4096])) -> Option<Pfn> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let mut page = std::boxed::Box::new([0u8; 4096]);
        f(&mut page);
        self.pages.lock().unwrap().insert(n, page);
        Some(Pfn(n))
    }

    fn live(&self) -> usize {
        self.pages.lock().unwrap().len()
    }
}

// SAFETY: `page_ptr` lends the address of the page's box, which stays
// where it is until the page is freed.
unsafe impl PageOps for Memory {
    fn unmap(&self, _s: &sched::Sleepable, _cut: &[crate::object::Evicted]) {}

    fn alloc_zeroed(&self) -> Option<Pfn> {
        self.make(|_| {})
    }

    fn alloc_copy(&self, from: Pfn) -> Option<Pfn> {
        let src = **self.pages.lock().unwrap().get(&from.0).unwrap();
        self.make(|p| *p = src)
    }

    fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<Pfn> {
        self.make(|p| fill(p))
    }

    fn reservations(&self) -> Option<&reserv::Table> {
        self.table.get()
    }

    fn reserve_block(&self) -> Option<Pfn> {
        if !self.blocks.load(Ordering::Relaxed) {
            return None;
        }
        // The last block given back whole first, as a buddy allocator may;
        // else numbers apart from `make`'s, aligned as a block's frames are.
        let n = self.spare.lock().unwrap().pop().unwrap_or_else(|| {
            self.next.fetch_add(1, Ordering::Relaxed) * super::reserv::PAGES + (1 << 40)
        });
        self.reserved
            .lock()
            .unwrap()
            .extend(n..n + super::reserv::PAGES);
        self.whole.lock().unwrap().insert(n);
        Some(Pfn(n))
    }

    unsafe fn claim(&self, pfn: Pfn, from: Option<Pfn>) {
        assert!(
            self.reserved.lock().unwrap().remove(&pfn.0),
            "claimed twice"
        );
        let page = from.map_or([0; 4096], |f| {
            **self.pages.lock().unwrap().get(&f.0).unwrap()
        });
        let was = self
            .pages
            .lock()
            .unwrap()
            .insert(pfn.0, std::boxed::Box::new(page));
        assert!(was.is_none(), "a frame in two places");
    }

    unsafe fn release_block(&self, first: Pfn) {
        assert!(self.whole.lock().unwrap().remove(&first.0), "not whole");
        let mut reserved = self.reserved.lock().unwrap();
        for n in first.0..first.0 + reserv::PAGES {
            assert!(reserved.remove(&n), "released with a frame claimed");
        }
        self.spare.lock().unwrap().push(first.0);
    }

    unsafe fn split_block(&self, first: Pfn) {
        assert!(self.whole.lock().unwrap().remove(&first.0), "not whole");
    }

    unsafe fn release_reserved(&self, first: Pfn, count: u64) {
        let block = first.0 - first.0 % reserv::PAGES;
        assert!(!self.whole.lock().unwrap().contains(&block), "not split");
        let mut reserved = self.reserved.lock().unwrap();
        for n in first.0..first.0 + count {
            assert!(reserved.remove(&n), "released twice");
        }
    }

    fn free(&self, pfn: Pfn) {
        assert!(self.pages.lock().unwrap().remove(&pfn.0).is_some());
        // SAFETY: a page being freed, just taken out of the pages.
        match self.table.get().map(|t| unsafe { t.unclaim(pfn) }) {
            None | Some(reserv::Unclaimed::Ordinary) => {}
            Some(reserv::Unclaimed::Kept) => assert!(self.reserved.lock().unwrap().insert(pfn.0)),
            Some(reserv::Unclaimed::Emptied(first)) => {
                assert!(self.reserved.lock().unwrap().insert(pfn.0));
                // SAFETY: the reservation is forgotten with none claimed.
                unsafe { self.release_block(first) };
            }
        }
    }

    fn access(&self, pfn: Pfn, f: &mut dyn FnMut(crate::object::PageBytes<'_>)) {
        f(crate::object::PageBytes::over(
            &mut self.pages.lock().unwrap().get_mut(&pfn.0).unwrap()[..],
        ));
    }

    fn page_ptr(&self, pfn: Pfn) -> Option<core::ptr::NonNull<u8>> {
        let mut pages = self.pages.lock().unwrap();
        core::ptr::NonNull::new(pages.get_mut(&pfn.0)?.as_mut_ptr())
    }
}

impl super::SwapSpace for Memory {
    fn alloc(&self) -> Option<u64> {
        let mut s = self.swap.lock().unwrap();
        s.1 += 1;
        let n = s.1;
        s.0.insert(n, std::boxed::Box::new([0; 4096]));
        Some(n)
    }

    fn free(&self, slot: u64) {
        assert!(
            self.swap.lock().unwrap().0.remove(&slot).is_some(),
            "slot freed twice"
        );
    }

    fn write(&self, slot: u64, page: &[u8]) -> Result<(), PagerError> {
        self.swap
            .lock()
            .unwrap()
            .0
            .get_mut(&slot)
            .unwrap()
            .copy_from_slice(page);
        Ok(())
    }

    fn read(&self, slot: u64, page: &mut [u8]) -> Result<(), PagerError> {
        page.copy_from_slice(&**self.swap.lock().unwrap().0.get(&slot).unwrap());
        Ok(())
    }

    fn read_pages(
        &self,
        slot: u64,
        pages: &Arc<super::FreshPages>,
    ) -> Option<Result<(), PagerError>> {
        let n = pages.len() / 4096;
        self.reads.lock().unwrap().push((slot, n));
        for k in 0..n {
            let bytes = **self.swap.lock().unwrap().0.get(&(slot + k as u64)).unwrap();
            pages.slice(k * 4096, 4096).copy_from(&bytes);
        }
        Some(Ok(()))
    }
}

/// Installs `mem` as the swap space for one test. The swap space is one for
/// the whole program, so the tests that use it run one at a time: the guard
/// is held to the test's end. (Two at once sent slots to each other's space.)
fn swap_space_for_test(mem: &'static Memory) -> std::sync::MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let guard = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    super::set_swap_space(mem);
    guard
}

/// Swaps out what `pick_anon` lists for `o`, as the page daemon does.
fn swap_out(mem: &'static Memory, o: &Arc<Object>) -> usize {
    use super::{Pick, swap_out_done};
    // This object alone (the global list holds other tests' too).
    let mut fresh = std::vec::Vec::new();
    o.pick_anon_here(64, &mut fresh, Pick::Fresh);
    let mut aged = std::vec::Vec::new();
    o.pick_anon_here(64, &mut aged, Pick::Aged);
    let mut n = 0;
    for e in &aged {
        if super::swap_out_clean(e) {
            n += 1;
            continue;
        }
        let slot = super::swap_slot().unwrap();
        let mut bytes = [0u8; 4096];
        super::read_for_swap(e, &mut bytes);
        super::swap_write(slot, &bytes).unwrap();
        n += usize::from(swap_out_done(e, Some(slot)));
    }
    let _ = (mem, fresh);
    n
}

#[test]
fn anonymous_pages_swap_out_and_come_back() {
    let mem = Memory::leak();
    let _one = swap_space_for_test(mem);
    let o = Object::process_anonymous(mem);
    // Pages of clusters apart, so each comes back alone.
    for i in 0..4 {
        let pfn = o.page_for_write(i * 16).unwrap();
        o.access(pfn, &mut |p| p.fill(0x10 + u8::try_from(i).unwrap()));
    }
    assert_eq!(o.resident(), 4);
    // Two looks: the first ages, the second takes.
    assert_eq!(swap_out(mem, &o), 4);
    assert_eq!(o.resident(), 0);
    assert_eq!(mem.live(), 0, "frames freed");
    assert_eq!(mem.swap.lock().unwrap().0.len(), 4);
    // A lookup says the page is to be had by a fill; the fill reads it.
    let found = o.lookup(32, false, false).unwrap();
    assert!(matches!(found, super::Found::Fill(..)));
    drop(found);
    let pfn = o.fill(32).unwrap();
    o.access(pfn, &mut |p| {
        assert!((0..p.len()).all(|i| p.byte(i) == 0x12))
    });
    assert_eq!(mem.swap.lock().unwrap().0.len(), 3, "its slot is back");
    // A write to a swapped page reads it first, so the rest is kept.
    let pfn = o.page_for_write(16).unwrap();
    o.access(pfn, &mut |p| {
        assert_eq!(p.byte(100), 0x11);
        p.write(&[7]);
    });
    // Cutting the object gives the slots of what went past back.
    o.truncate(&sleeper(), 1);
    assert_eq!(mem.swap.lock().unwrap().0.len(), 1, "page 0 is still out");
    drop(o);
    assert_eq!(mem.swap.lock().unwrap().0.len(), 0);
}

/// A fault on a swapped page brings its neighbors in with it where their
/// slots follow one another: the aligned cluster of one out of order, and
/// further and further ahead of faults in order.
#[test]
fn swapped_pages_come_back_in_clusters() {
    let mem = Memory::leak();
    let _one = swap_space_for_test(mem);
    let o = Object::process_anonymous(mem);
    for i in 0..64 {
        let pfn = o.page_for_write(i).unwrap();
        o.access(pfn, &mut |p| p.fill(u8::try_from(i).unwrap()));
    }
    assert_eq!(swap_out(mem, &o), 64);
    let read = || std::mem::take(&mut *mem.reads.lock().unwrap());
    let check = |i: u64| {
        let pfn = o.resident_page(i).expect("read in");
        o.access(pfn, &mut |p| assert_eq!(u64::from(p.byte(9)), i));
    };
    // Out of order: pages 32 to 47, whose slots are the 33rd on.
    o.fill_for_fault(37).unwrap();
    assert_eq!(read(), [(33, 16)]);
    (32..48).for_each(check);
    assert_eq!(o.resident(), 16);
    assert_eq!(
        mem.swap.lock().unwrap().0.len(),
        64,
        "they hold their slots"
    );
    // In order after it: 7 ahead, then 15; short at the end of what is out.
    o.fill_for_fault(48).unwrap();
    assert_eq!(read(), [(49, 8)]);
    o.fill_for_fault(56).unwrap();
    assert_eq!(read(), [(57, 8)]);
    (32..64).for_each(check);
    // A cluster stops where a page is here already (5: written anew, never
    // read), on both sides of it.
    o.page_for_overwrite(5).unwrap();
    assert_eq!(read(), []);
    o.fill_for_fault(2).unwrap();
    assert_eq!(read(), [(1, 5)]);
    o.fill_for_fault(8).unwrap();
    assert_eq!(read(), [(7, 10)]);
    // And where the slots do not follow one another.
    let apart = Object::process_anonymous(mem);
    apart.page_for_write(0).unwrap();
    assert_eq!(swap_out(mem, &apart), 1);
    let gap = super::swap_slot().unwrap();
    apart.page_for_write(1).unwrap();
    assert_eq!(swap_out(mem, &apart), 1);
    apart.fill_for_fault(0).unwrap();
    assert_eq!(read(), [(gap - 1, 1)]);
    super::swap_free(gap);
}

/// A page read back for a fault holds its slot until it may be written,
/// and leaves again without a write meanwhile.
#[test]
fn a_page_read_back_holds_its_slot_until_written() {
    let mem = Memory::leak();
    let _one = swap_space_for_test(mem);
    let o = Object::process_anonymous(mem);
    for i in 0..4 {
        let pfn = o.page_for_write(i).unwrap();
        o.access(pfn, &mut |p| p.fill(1 + u8::try_from(i).unwrap()));
    }
    assert_eq!(swap_out(mem, &o), 4);
    let slots = || -> std::vec::Vec<u64> {
        let mut s: std::vec::Vec<u64> = mem.swap.lock().unwrap().0.keys().copied().collect();
        s.sort_unstable();
        s
    };
    let first = slots();
    o.fill_for_fault(0).unwrap();
    assert_eq!(o.resident(), 4);
    assert!((0..4).all(|i| o.keeps_copy(i, false)));
    assert_eq!(slots(), first);
    // Unwritten, they leave to the same slots.
    assert_eq!(swap_out(mem, &o), 4);
    assert_eq!((o.resident(), mem.live()), (0, 0));
    assert_eq!(slots(), first);
    // A fault that writes gives the slot back, and so does everyone who is
    // handed the page.
    o.fill_for_fault(0).unwrap();
    assert!(!o.keeps_copy(0, true));
    assert!(!o.keeps_copy(0, false));
    assert_eq!(slots().len(), 3);
    o.page_for_write(1).unwrap();
    assert_eq!(slots().len(), 2);
    o.page_here(2).unwrap();
    assert_eq!(slots().len(), 1);
    o.pages_for_overwrite(3, &mut [None]);
    assert_eq!(slots().len(), 0);
    // A written page is written out anew.
    let pfn = o.page_for_write(1).unwrap();
    o.access(pfn, &mut |p| p.fill(9));
    assert_eq!(swap_out(mem, &o), 4);
    assert_eq!(slots().len(), 4);
    let pfn = o.fill(1).unwrap();
    o.access(pfn, &mut |p| assert_eq!(p.byte(7), 9));
    // Slots wanted, or their device going, or their pages cut off: given
    // back, the pages staying.
    assert_eq!((o.resident(), slots().len()), (4, 3));
    super::swap_forget_copies();
    assert_eq!((o.resident(), slots().len()), (4, 0));
    assert_eq!(swap_out(mem, &o), 4);
    o.fill_for_fault(0).unwrap();
    super::swap_in_range(0, u64::MAX).unwrap();
    assert_eq!((o.resident(), slots().len()), (4, 0));
    assert_eq!(swap_out(mem, &o), 4);
    o.fill_for_fault(0).unwrap();
    o.truncate(&sleeper(), 2);
    assert_eq!(slots().len(), 2);
    drop(o);
    assert_eq!(slots().len(), 0);
}

/// Bytes a write brings to a page that came back from swap meanwhile are a
/// write to it: its slot, with the old ones, is given back.
#[test]
fn a_filled_page_that_lost_the_race_gives_up_the_copy() {
    let mem = Memory::leak();
    let _one = swap_space_for_test(mem);
    let o = Object::process_anonymous(mem);
    o.page_for_write(0).unwrap();
    assert_eq!(swap_out(mem, &o), 1);
    let new = o.alloc_filled(&mut |p| p.fill(5)).unwrap();
    o.fill_for_fault(0).unwrap();
    assert!(o.keeps_copy(0, false));
    o.insert_filled_run(&[(0, new)]);
    assert!(!o.keeps_copy(0, false));
    assert_eq!(mem.swap.lock().unwrap().0.len(), 0);
    assert_eq!(swap_out(mem, &o), 1);
    let pfn = o.fill(0).unwrap();
    o.access(pfn, &mut |p| assert_eq!(p.byte(9), 5));
}

/// A shadow's copy out on the swap device still hides the page below it
/// when the two fold into one.
#[test]
fn a_swapped_copy_survives_a_collapse() {
    let mem = Memory::leak();
    let _one = swap_space_for_test(mem);
    let below = Object::process_anonymous(mem);
    below.page_for_write(0).unwrap();
    let shadow = Object::shadow(Arc::clone(&below), 0);
    let copy = shadow.page_for_write(0).unwrap();
    shadow.access(copy, &mut |p| p.fill(7));
    assert_eq!(swap_out(mem, &shadow), 1);
    drop(below);
    shadow.collapse();
    assert_eq!(mem.live(), 0, "the older page went");
    let pfn = shadow.fill_for_fault(0).unwrap();
    shadow.access(pfn, &mut |p| assert_eq!(p.byte(9), 7));
    // A page that holds its slot takes it along as it moves up.
    let top = Object::shadow(shadow, 0);
    top.collapse();
    assert!(top.keeps_copy(0, false));
    assert_eq!(mem.swap.lock().unwrap().0.len(), 1);
    drop(top);
    assert_eq!(mem.swap.lock().unwrap().0.len(), 0);
}

/// A shadow's own copy of a page, out on the swap device, still hides the
/// page below it: nothing may map the older one meanwhile (a prefault used
/// to, and programs saw their unrelocated pointers).
#[test]
fn a_swapped_copy_hides_the_page_below() {
    let mem = Memory::leak();
    let _one = swap_space_for_test(mem);
    let below = Object::process_anonymous(mem);
    below.page_for_write(0).unwrap();
    let shadow = Object::shadow(Arc::clone(&below), 0);
    let copy = shadow.page_for_write(0).unwrap();
    shadow.access(copy, &mut |p| p.sub(5, 1).write(&[9]));
    assert!(shadow.resident_page(0).is_some());
    assert_eq!(swap_out(mem, &shadow), 1);
    assert_eq!(shadow.resident(), 0);
    assert!(below.resident_page(0).is_some());
    assert!(
        shadow.resident_page(0).is_none(),
        "the older page must not show"
    );
    assert!(shadow.code_page(0).is_none());
    // And the copy reads back with what was written to it.
    let pfn = shadow.fill(0).unwrap();
    shadow.access(pfn, &mut |p| assert_eq!(p.byte(5), 9));
}

/// What a process has on swap is counted through its shadows (the out-of-memory kill's size).
#[test]
fn swapped_pages_are_counted_through_the_chain() {
    let mem = Memory::leak();
    let _one = swap_space_for_test(mem);
    let below = Object::process_anonymous(mem);
    for i in 0..4 {
        below.page_for_write(i).unwrap();
    }
    assert_eq!(swap_out(mem, &below), 4);
    let shadow = Object::shadow(Arc::clone(&below), 0);
    shadow.page_for_write(1).unwrap();
    assert_eq!(shadow.swapped_pages(0, 4), 4);
    assert_eq!(shadow.swapped_pages(2, 2), 2);
    assert_eq!(shadow.swapped_pages(4, 4), 0);
    assert_eq!(below.swapped_pages(0, 2), 2);
}

#[test]
fn page_bytes_copy_by_address() {
    use crate::object::PageBytes;
    let mut page = [0u8; 64];
    let p = PageBytes::over(&mut page);
    assert_eq!((p.len(), p.is_empty()), (64, false));
    p.fill(0x11);
    p.sub(8, 4).write(b"abcd");
    p.from(60).fill(0);
    let mut out = [0u8; 6];
    p.sub(7, 6).read(&mut out);
    assert_eq!(&out, b"\x11abcd\x11");
    assert_eq!((p.byte(8), p.byte(59), p.byte(63)), (b'a', 0x11, 0));
    // Past the end: nothing, not a panic.
    assert!(p.from(100).is_empty());
    let mut v = std::vec![9u8];
    v.reserve(4);
    p.sub(8, 4).append_to(&mut v);
    assert_eq!(v, b"\x09abcd");
    let mut other = [0u8; 8];
    crate::object::PageBytes::over(&mut other).write_from(p.sub(8, 4));
    assert_eq!(&other, b"abcd\0\0\0\0");
    assert_eq!(&page[8..12], b"abcd");
}

#[test]
#[should_panic(expected = "of 64")]
fn page_bytes_do_not_reach_past_their_end() {
    let mut page = [0u8; 64];
    let _ = crate::object::PageBytes::over(&mut page).sub(60, 5);
}

#[test]
fn a_lent_page_alone_is_held() {
    let pager = Recorder::new(8, 1, None);
    let o = Object::with_pager(Frames::leak(true), pager as Arc<dyn Pager>);
    for i in 0..8 {
        o.page_for_overwrite(i).unwrap();
    }
    let run = o.lend_page(3).unwrap().expect("pages with fixed places");
    let part = run.slice(100, 200);
    // The page daemon takes every other clean page of it.
    assert_eq!(o.drop_clean(100), 7);
    assert!(o.page_here(3).is_some() && o.page_here(2).is_none());
    drop(run);
    assert_eq!(o.drop_clean(100), 0, "a part of the loan still holds it");
    // A writer short of memory leaves it too, and so does freeing a range.
    o.page_for_overwrite(1).unwrap();
    let io = o.io();
    assert_eq!(o.drop_clean_behind(&io, 8, 100), 1);
    drop(io);
    o.free_range(0, 8);
    assert!(o.page_here(3).is_some());
    drop(part);
    assert_eq!(o.drop_clean(100), 1);
    assert!(o.page_here(3).is_none());
}

/// Where [`Memory`]'s blocks are numbered from.
const BLOCKS: u64 = 1 << 40;

/// A memory that hands out blocks, reservations on (for the whole process:
/// no other memory here hands out blocks).
fn reserving() -> &'static Memory {
    reserv::set_enabled(true);
    let mem = Memory::leak();
    mem.blocks.store(true, Ordering::Relaxed);
    mem.table
        .set(reserv::Table::new([
            Pfn(BLOCKS)..Pfn(BLOCKS + 64 * reserv::PAGES)
        ]))
        .unwrap();
    mem
}

/// A fault on page `index` of `o`, mapped so that index 0 is at `zero`, in an
/// entry of `pages` pages from there.
fn fault_at(o: &Arc<Object>, zero: u64, pages: u64, index: u64, below: Option<Pfn>) -> Pfn {
    let page = crate::VirtAddr::new(zero + index * 4096);
    let entry = crate::VirtAddr::new(zero)..crate::VirtAddr::new(zero + pages * 4096);
    let block = o.reservation_at(page, index, entry);
    o.insert_reserved(index, below, block).unwrap()
}

const BLOCK: u64 = reserv::PAGES * 4096;

#[test]
fn a_block_of_memory_serves_a_block_of_addresses() {
    let mem = reserving();
    let o = Object::process_anonymous(mem);
    // An entry that starts 3 pages short of a 2 MiB boundary: the colour is
    // taken from the addresses, so the blocks are at indices 3, 515, ...
    let zero = 7 * BLOCK - 3 * 4096;
    let a = fault_at(&o, zero, 2000, 3, None);
    assert_eq!(a.0 % reserv::PAGES, 0, "the block's first frame");
    assert_eq!(fault_at(&o, zero, 2000, 514, None).0, a.0 + 511);
    assert_eq!(fault_at(&o, zero, 2000, 10, None).0, a.0 + 7);
    assert_eq!(mem.reserved(), 509);
    assert_eq!(mem.live(), 3);
    // Before the first whole block, and one that runs past the entry.
    let b = fault_at(&o, zero, 2000, 1, None);
    assert!(b.0 < 1 << 40);
    assert!(fault_at(&o, zero, 2000, 1999, None).0 < 1 << 40);
    assert_eq!(mem.reserved(), 509);
    // A mapping that does not line up with the colour takes none.
    assert!(fault_at(&o, zero + 4096, 2000, 600, None).0 < 1 << 40);
    drop(o);
    assert_eq!((mem.live(), mem.reserved()), (0, 0));
}

#[test]
fn reclaiming_takes_only_unused_frames() {
    let mem = reserving();
    let o = Object::process_anonymous(mem);
    let a = fault_at(&o, BLOCK, 1024, 5, None);
    assert_eq!(mem.table.get().unwrap().stats().made, 1);
    assert_eq!(reserv::reclaim(mem, u64::MAX), 511);
    assert_eq!((mem.live(), mem.reserved()), (1, 0));
    assert_eq!(o.page_here(5), Some(a));
    // Pages are there: no second reservation over them.
    assert!(fault_at(&o, BLOCK, 1024, 6, None).0 < BLOCKS);
    assert_eq!(mem.reserved(), 0);
    drop(o);
    assert_eq!(mem.live(), 0);
}

#[test]
fn a_freed_page_goes_back_to_its_block_and_an_empty_block_goes_whole() {
    let mem = reserving();
    let table = mem.table.get().unwrap();
    let o = Object::process_anonymous(mem);
    let first = fault_at(&o, BLOCK, 1536, 0, None);
    for i in 1..512 {
        assert_eq!(fault_at(&o, BLOCK, 1536, i, None).0, first.0 + i);
    }
    assert_eq!((mem.live(), mem.reserved()), (512, 0));
    fault_at(&o, BLOCK, 1536, 700, None);
    fault_at(&o, BLOCK, 1536, 1100, None);
    assert_eq!((mem.live(), mem.reserved()), (514, 1022));
    // A page freed from a full block, and the same again: the same frame.
    o.free_range(7, 8);
    assert_eq!((mem.live(), mem.reserved()), (513, 1023));
    assert_eq!(fault_at(&o, BLOCK, 1536, 7, None).0, first.0 + 7);
    // Part of one block, the whole of the next: both are empty then.
    o.free_range(600, 1536);
    assert_eq!((mem.live(), mem.reserved()), (512, 0));
    assert_eq!(table.stats().freed, 2);
    // A new block serves the range again.
    assert!(fault_at(&o, BLOCK, 1536, 700, None).0 >= BLOCKS);
    assert_eq!(mem.reserved(), 511);
    drop(o);
    assert_eq!((mem.live(), mem.reserved()), (0, 0));
    assert_eq!(table.stats().freed, 4);
    assert_eq!(table.stats().broken, 0);
}

#[test]
fn an_object_that_goes_breaks_what_its_pages_left() {
    let mem = reserving();
    let table = mem.table.get().unwrap();
    // A page that moves into the shadow above, as a collapse does it.
    let below = Object::process_anonymous(mem);
    let a = fault_at(&below, BLOCK, 512, 9, None);
    let top = Object::shadow(below, 0);
    top.collapse();
    assert_eq!(top.page_here(9), Some(a), "moved");
    assert_eq!(table.stats().broken, 1);
    assert_eq!((mem.live(), mem.reserved()), (1, 0));
    drop(top);
    assert_eq!((mem.live(), mem.reserved()), (0, 0));
}

#[test]
fn a_shadow_copies_into_its_own_block() {
    let mem = reserving();
    let below = Object::process_anonymous(mem);
    let from = fault_at(&below, BLOCK, 512, 9, None);
    below.access(from, &mut |p| p.fill(0x5a));
    let top = Object::shadow(Arc::clone(&below), 0);
    let copy = fault_at(&top, BLOCK, 512, 9, Some(from));
    assert_ne!(copy, from);
    assert_eq!(copy.0 % reserv::PAGES, 9);
    top.access(copy, &mut |p| {
        assert!((0..p.len()).all(|i| p.byte(i) == 0x5a))
    });
    assert_eq!(mem.reserved(), 1022);
    drop(top);
    drop(below);
    assert_eq!((mem.live(), mem.reserved()), (0, 0));
}

#[test]
fn a_block_that_comes_back_serves_one_range_only() {
    let mem = reserving();
    let table = mem.table.get().unwrap();
    let o = Object::process_anonymous(mem);
    let first = fault_at(&o, BLOCK, 1024, 0, None);
    o.free_range(0, 1);
    assert_eq!(table.stats().freed, 1);
    // The same block, now for the second range: the first's old note of it
    // claims nothing there.
    assert_eq!(fault_at(&o, BLOCK, 1024, 512, None), first);
    let other = fault_at(&o, BLOCK, 1024, 3, None);
    assert_ne!(other.0 / reserv::PAGES, first.0 / reserv::PAGES);
    assert_eq!(fault_at(&o, BLOCK, 1024, 515, None).0, first.0 + 3);
    drop(o);
    assert_eq!((mem.live(), mem.reserved()), (0, 0));
}

#[test]
fn reclaiming_passes_full_reservations_by() {
    let mem = reserving();
    let table = mem.table.get().unwrap();
    let o = Object::process_anonymous(mem);
    let first = fault_at(&o, BLOCK, 1024, 0, None);
    assert!(!table.full(first));
    for i in 1..512 {
        fault_at(&o, BLOCK, 1024, i, None);
    }
    assert!(table.full(first));
    fault_at(&o, BLOCK, 1024, 700, None);
    assert_eq!(reserv::reclaim(mem, 1), 511);
    assert_eq!(table.stats().reclaimed, 1, "the full one stays");
    assert_eq!(table.stats().filled, 1);
    assert_eq!(reserv::reclaim(mem, 1), 0);
    // A page freed from it makes it one to take from again.
    o.free_range(5, 6);
    assert!(!table.full(first));
    assert_eq!(reserv::reclaim(mem, 1), 1);
    drop(o);
    assert_eq!((mem.live(), mem.reserved()), (0, 0));
}
