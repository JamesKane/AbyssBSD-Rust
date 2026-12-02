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

use super::{IoBuf, Object, PageIndex, PageOps, Pager, PagerError};
use crate::Pfn;

#[global_allocator]
static ALLOCATOR: Watched = Watched;

/// Page frames with no memory behind them: only their numbers. With
/// `fixed`, each says it has a place, so write-back lends it uncopied
/// (nothing here reads through the pointer).
struct Frames {
    next: AtomicU64,
    accesses: AtomicU64,
    fixed: bool,
}

impl Frames {
    fn leak(fixed: bool) -> &'static Self {
        Box::leak(Box::new(Self {
            next: AtomicU64::new(1),
            accesses: AtomicU64::new(0),
            fixed,
        }))
    }

    /// How many times a page's bytes were reached.
    fn accessed(&self) -> u64 {
        self.accesses.load(Ordering::Relaxed)
    }

    fn take(&self) -> Option<Pfn> {
        Some(Pfn(self.next.fetch_add(1, Ordering::Relaxed)))
    }
}

impl PageOps for Frames {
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

    fn access(&self, _pfn: Pfn, f: &mut dyn FnMut(&mut [u8])) {
        self.accesses.fetch_add(1, Ordering::Relaxed);
        f(&mut [0; 4096]);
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

/// Cutting an object something else holds zeroes the pages past the cut,
/// however many, with no list of them.
#[test]
fn truncating_a_held_object_makes_no_large_request() {
    let pager = Recorder::new(256, 1, None);
    let frames = Frames::leak(false);
    let o = dirty(frames, &pager, 0, MANY);
    let held = Arc::clone(&o);
    let before = frames.accessed();
    let largest = watch(|| o.truncate(100));
    assert!(largest <= MOST, "asked for {largest} bytes");
    assert_eq!(frames.accessed() - before, MANY - 100);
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
