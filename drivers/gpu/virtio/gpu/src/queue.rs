// SPDX-License-Identifier: BSD-2-Clause
//! The control queue: commands go in, and what each one held is given back
//! when the device answers. Answers are collected when the next command is
//! sent, and, once the driver has set up the queue's interrupt, when the
//! device raises it ([`Control::poll`]). A command with a fence is answered
//! when its work is done, which finishes the fence.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};

use drm::Fence;
use sync::SpinLock;
use vfs::event::Wake;
use virtio::Virtqueue;
use vm::dma::{DmaCoherent, DmaTag};

use crate::display::Host;
use crate::proto::{self, Command};

/// A command's slot: the request, then the short answer.
const SLOT: usize = 192;
const ANSWER_AT: usize = 128;

/// How long to wait for the device, in steps of [`STEP_US`]: a second.
const TRIES: u32 = 10_000;
/// For room in the queue behind work that may take long: a minute.
const WAIT_TRIES: u32 = 600_000;
const STEP_US: u64 = 100;

/// The end of a command with a fence: the device's answer to it.
pub(crate) struct Completion {
    done: AtomicBool,
    waiters: SpinLock<Vec<Arc<dyn Wake>>>,
    control: Weak<Control>,
}

impl Completion {
    fn complete(&self) {
        self.done.store(true, Ordering::Release);
        // Woken outside any lock of the queue: a waiter looks again.
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for w in waiters {
            w.wake();
        }
    }
}

impl Fence for Completion {
    fn signaled(&self) -> bool {
        if self.done.load(Ordering::Acquire) {
            return true;
        }
        // Without waiting for the interrupt: whoever looks collects.
        if let Some(c) = self.control.upgrade() {
            c.poll();
        }
        self.done.load(Ordering::Acquire)
    }

    fn wait(&self, s: &sched::Sleepable, ns: u64) -> bool {
        if self.signaled() {
            return true;
        }
        let Some(c) = self.control.upgrade() else {
            return self.signaled();
        };
        // Asleep until the interrupt collects the answer; a lost interrupt
        // costs the timeout, not the wait.
        let step = ns.min(5_000_000);
        let mut left = ns;
        while left > 0 {
            if bus::manager().wait_timeout(
                s,
                &c.answers,
                &mut || self.done.load(Ordering::Acquire),
                step,
            ) || self.signaled()
            {
                return true;
            }
            left = left.saturating_sub(step);
        }
        false
    }

    fn register(&self, w: &Arc<dyn Wake>) {
        self.waiters.lock().push(Arc::clone(w));
        // It may have finished before it was asked.
        if self.done.load(Ordering::Acquire) {
            let waiters = core::mem::take(&mut *self.waiters.lock());
            for w in waiters {
                w.wake();
            }
        }
    }
}

/// What a command holds until the device answers it.
struct Pending {
    slot: usize,
    /// The backing entries it carries.
    backing: Option<DmaCoherent<u8>>,
    keep: Option<Arc<dyn Any + Send + Sync>>,
    /// Finished when it is answered (an error answer finishes it too: the
    /// work is over).
    fence: Option<Arc<Completion>>,
}

struct Ring {
    vq: Virtqueue,
    slots: DmaCoherent<u8>,
    free: Vec<usize>,
    /// By the head descriptor of its chain.
    pending: Vec<Option<Pending>>,
    /// Answers that were errors.
    errors: u32,
    /// The last fence number given: numbers are given in the order the
    /// commands are queued, as the host retires a ring's fences by number
    /// (a fence queued after a higher one would never be reported).
    fence_seq: u64,
}

impl Ring {
    /// Takes the answered commands out, for the caller to drop once it has
    /// let go of the lock.
    fn collect(&mut self, done: &mut Vec<Pending>) {
        while let Ok(Some(used)) = self.vq.pop() {
            let Some(p) = self
                .pending
                .get_mut(usize::from(used.head))
                .and_then(Option::take)
            else {
                continue;
            };
            let kind = self.slots.read_at::<u32>(p.slot * SLOT + ANSWER_AT);
            // An answer with its own buffer left the slot's as it was: 0.
            if kind >= 0x1200 {
                if self.errors < 8 {
                    let sent = self.slots.read_at::<u32>(p.slot * SLOT);
                    bus::manager().log(format_args!(
                        "vtgpu: command {sent:#x} failed with {kind:#x}"
                    ));
                }
                self.errors = self.errors.saturating_add(1);
            }
            self.free.push(p.slot);
            done.push(p);
        }
    }
}

/// The control queue.
pub(crate) struct Control {
    tag: DmaTag,
    ring: SpinLock<Ring>,
    /// Where those waiting for a fence sleep; woken when answers are
    /// collected.
    answers: sched::WaitQueue,
}

impl core::fmt::Debug for Control {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Control")
    }
}

impl Control {
    pub(crate) fn new(tag: DmaTag, vq: Virtqueue) -> Option<Self> {
        // A command takes up to three descriptors: request, entries, answer.
        let size = usize::from(vq.ring().size());
        let n = size / 3;
        if n == 0 {
            return None;
        }
        vq.set_interrupts(false);
        let slots = tag.coherent::<u8>(n * SLOT).ok()?;
        Some(Self {
            tag,
            answers: sched::WaitQueue::new(),
            ring: SpinLock::new(Ring {
                vq,
                slots,
                free: (0..n).collect(),
                pending: (0..size).map(|_| None).collect(),
                errors: 0,
                fence_seq: 0,
            }),
        })
    }

    /// Queues `cmd` with its entries; the answer goes to `answer`, or to the
    /// command's slot. The head of its chain.
    fn submit(
        &self,
        cmd: Command,
        backing: &[u8],
        mut keep: Option<Arc<dyn Any + Send + Sync>>,
        answer: Option<&DmaCoherent<u8>>,
        mut fence: Option<Arc<Completion>>,
        tries: u32,
    ) -> Option<u16> {
        let mut request = cmd.encode();
        let mut backing = if backing.is_empty() {
            None
        } else {
            let b = self.tag.coherent::<u8>(backing.len()).ok()?;
            b.copy_from_slice(0, backing);
            Some(b)
        };
        for _ in 0..tries {
            let mut done = Vec::new();
            let head = {
                let mut r = self.ring.lock();
                r.collect(&mut done);
                r.free.pop().and_then(|slot| {
                    let at = slot * SLOT;
                    if fence.is_some() {
                        r.fence_seq += 1;
                        request[8..16].copy_from_slice(&r.fence_seq.to_le_bytes());
                    }
                    r.slots.copy_from_slice(at, &request);
                    r.slots.write_at::<u32>(at + ANSWER_AT, 0);
                    let base = r.slots.bus_addr() + u64::try_from(at).ok()?;
                    let mut out = [(base, u32::try_from(request.len()).ok()?), (0, 0)];
                    let mut n = 1;
                    if let Some(b) = &backing {
                        out[1] = (b.bus_addr(), u32::try_from(b.len()).ok()?);
                        n = 2;
                    }
                    let inp = answer.map_or(
                        (base + ANSWER_AT as u64, u32::try_from(proto::HEADER).ok()?),
                        |a| (a.bus_addr(), u32::try_from(a.len()).unwrap_or(0)),
                    );
                    let Ok(head) = r.vq.push(&out[..n], &[inp]) else {
                        r.free.push(slot);
                        return None;
                    };
                    if let Some(p) = r.pending.get_mut(usize::from(head)) {
                        *p = Some(Pending {
                            slot,
                            backing: backing.take(),
                            keep: keep.take(),
                            fence: fence.take(),
                        });
                    }
                    r.vq.kick();
                    Some(head)
                })
            };
            // Freeing memory is not for a spin lock's holder.
            self.finish(done);
            if head.is_some() {
                return head;
            }
            bus::manager().delay_us(STEP_US);
        }
        None
    }

    /// Sends `cmd` and waits for its answer, `len` bytes or fewer: for the
    /// few questions asked at attach.
    pub(crate) fn ask(&self, cmd: Command) -> Option<Vec<u8>> {
        self.ask_len(cmd, &[], cmd.answer_len())
    }

    /// As [`Control::ask`], for a command with `payload` after it and an
    /// answer of `len` bytes.
    pub(crate) fn ask_len(&self, cmd: Command, payload: &[u8], len: usize) -> Option<Vec<u8>> {
        let answer = self.tag.coherent::<u8>(len).ok()?;
        answer.write_at::<u32>(0, 0);
        let head = self.submit(cmd, payload, None, Some(&answer), None, TRIES)?;
        for _ in 0..TRIES {
            let mut done = Vec::new();
            let waiting = {
                let mut r = self.ring.lock();
                r.collect(&mut done);
                r.pending
                    .get(usize::from(head))
                    .is_some_and(Option::is_some)
            };
            // Other commands' answers may have come with it: their fences
            // are finished here, or no one would.
            self.finish(done);
            if !waiting {
                let mut out = alloc::vec![0; answer.len()];
                answer.copy_to_slice(0, &mut out);
                return Some(out);
            }
            bus::manager().delay_us(STEP_US);
        }
        // The device may still write the answer: its memory stays its.
        core::mem::forget(answer);
        None
    }
}

/// A buffer's pages in the device's translation, unmapped when dropped.
struct Mapped {
    domain: Arc<dyn vm::dma::IoDomain>,
    mapping: vm::dma::IoMapping,
    /// The buffer's pages (not the buffer: a buffer may carry the thing
    /// that holds this).
    _pages: Arc<vm::object::Object>,
}

impl Drop for Mapped {
    fn drop(&mut self) {
        self.domain.unmap(&self.mapping);
    }
}

impl Control {
    /// The device's address of each page of `gem`, and what keeps them
    /// valid: the buffer, and behind a translating unit the mapping made
    /// for it.
    pub(crate) fn backing(
        &self,
        gem: &Arc<drm::gem::Gem>,
    ) -> Option<(Vec<u64>, Arc<dyn Any + Send + Sync>)> {
        let (object, _) = gem.mapping(0, gem.pages()).ok()?;
        let Some(domain) = self.tag.domain() else {
            return Some((gem.phys_pages().ok()?, object as _));
        };
        let frames = gem.frames().ok()?;
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for f in &frames {
            let pa = f.addr().get();
            match runs.last_mut() {
                Some((start, len)) if *start + *len == pa => *len += 4096,
                _ => runs.push((pa, 4096)),
            }
        }
        let mapping = domain.map(&runs, false, self.tag.constraints()).ok()?;
        let pages = (0..frames.len() as u64)
            .map(|i| mapping.addr + i * 4096)
            .collect();
        let keep = Mapped {
            domain: Arc::clone(domain),
            mapping,
            _pages: object,
        };
        Some((pages, Arc::new(keep)))
    }

    /// Memory for `n` pixels, zeroed, that the device may read.
    pub(crate) fn pixels(&self, n: usize) -> Option<DmaCoherent<u32>> {
        self.tag.coherent::<u32>(n).ok()
    }

    /// For a panic: copies and shows `rect` of `resource` if nothing holds
    /// the ring, without waiting for the device or freeing anything.
    pub(crate) fn try_copy(&self, resource: u32, rect: proto::Rect) {
        let Some(mut r) = self.ring.try_lock() else {
            return;
        };
        for cmd in [
            Command::TransferToHost {
                resource,
                rect,
                offset: 0,
            },
            Command::Flush { resource, rect },
        ] {
            let request = cmd.encode();
            let Some(slot) = r.free.pop() else {
                return;
            };
            let at = slot * SLOT;
            r.slots.copy_from_slice(at, &request);
            r.slots.write_at::<u32>(at + ANSWER_AT, 0);
            let base = r.slots.bus_addr() + at as u64;
            let (Ok(len), Ok(alen)) = (u32::try_from(request.len()), u32::try_from(proto::HEADER))
            else {
                return;
            };
            if let Ok(head) =
                r.vq.push(&[(base, len)], &[(base + ANSWER_AT as u64, alen)])
            {
                if let Some(p) = r.pending.get_mut(usize::from(head)) {
                    *p = Some(Pending {
                        slot,
                        backing: None,
                        keep: None,
                        fence: None,
                    });
                }
                r.vq.kick();
            } else {
                r.free.push(slot);
                return;
            }
        }
    }
}

impl Control {
    /// Sends `cmd` with `payload` after it, answered when its work is done:
    /// the fence it gives finishes then. The caller may be made to wait for
    /// room in the queue, as long as the work in it takes.
    pub(crate) fn send_fenced(
        self: &Arc<Self>,
        cmd: Command,
        payload: &[u8],
        keep: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Option<Arc<Completion>> {
        let fence = Arc::new(Completion {
            done: AtomicBool::new(false),
            waiters: SpinLock::new(Vec::new()),
            control: Arc::downgrade(self),
        });
        self.submit(
            cmd,
            payload,
            keep,
            None,
            Some(Arc::clone(&fence)),
            WAIT_TRIES,
        )?;
        Some(fence)
    }

    /// Sends `cmd` with `payload` and waits as long as the device takes to
    /// answer: the error of its answer is `false`.
    pub(crate) fn run(&self, cmd: Command, payload: &[u8]) -> bool {
        self.code(cmd, payload).is_some_and(|c| c < 0x1200)
    }

    /// As [`Control::run`], with the answer's type (`None` if there was
    /// none).
    pub(crate) fn code(&self, cmd: Command, payload: &[u8]) -> Option<u32> {
        self.ask_len(cmd, payload, proto::HEADER)
            .map(|a| proto::answer_type(&a))
    }

    /// Collects the answers there are, finishing their fences: what the
    /// queue's interrupt does, and what waiting for a fence does.
    pub(crate) fn poll(&self) {
        let mut done = Vec::new();
        if let Some(mut r) = self.ring.try_lock() {
            r.collect(&mut done);
        }
        self.finish(done);
    }

    /// Finishes the fences of answered commands, wakes whoever sleeps for
    /// them, and lets go of what the commands held.
    fn finish(&self, done: Vec<Pending>) {
        if done.is_empty() {
            return;
        }
        for p in done {
            if let Some(f) = &p.fence {
                f.complete();
            }
            drop((p.backing, p.keep));
        }
        self.answers.wake_all();
    }

    /// Lets the device interrupt for the answers it puts back.
    pub(crate) fn enable_interrupts(&self) {
        self.ring.lock().vq.set_interrupts(true);
    }
}

impl Host for Control {
    fn send(
        &self,
        cmd: Command,
        backing: Vec<u8>,
        keep: Option<Arc<dyn Any + Send + Sync>>,
    ) -> bool {
        let ok = self
            .submit(cmd, &backing, keep, None, None, TRIES)
            .is_some();
        if !ok {
            bus::manager().log(format_args!("vtgpu: the device is not answering"));
        }
        ok
    }
}
