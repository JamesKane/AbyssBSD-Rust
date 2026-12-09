// SPDX-License-Identifier: BSD-2-Clause
//! The control queue: commands go in, and what each one held is given back
//! when the device answers. No interrupt: answers are collected when the
//! next command is sent.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;

use sync::SpinLock;
use virtio::Virtqueue;
use vm::dma::{DmaCoherent, DmaTag};

use crate::display::Host;
use crate::proto::{self, Command};

/// A command's slot: the request, then the short answer.
const SLOT: usize = 128;
const ANSWER_AT: usize = 64;

/// How long to wait for the device, in steps of [`STEP_US`]: a second.
const TRIES: u32 = 10_000;
const STEP_US: u64 = 100;

/// What a command holds until the device answers it.
struct Pending {
    slot: usize,
    /// The backing entries it carries.
    backing: Option<DmaCoherent<u8>>,
    keep: Option<Arc<dyn Any + Send + Sync>>,
}

struct Ring {
    vq: Virtqueue,
    slots: DmaCoherent<u8>,
    free: Vec<usize>,
    /// By the head descriptor of its chain.
    pending: Vec<Option<Pending>>,
    /// Answers that were errors.
    errors: u32,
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
            ring: SpinLock::new(Ring {
                vq,
                slots,
                free: (0..n).collect(),
                pending: (0..size).map(|_| None).collect(),
                errors: 0,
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
    ) -> Option<u16> {
        let request = cmd.encode();
        let mut backing = if backing.is_empty() {
            None
        } else {
            let b = self.tag.coherent::<u8>(backing.len()).ok()?;
            b.copy_from_slice(0, backing);
            Some(b)
        };
        for _ in 0..TRIES {
            let mut done = Vec::new();
            let head = {
                let mut r = self.ring.lock();
                r.collect(&mut done);
                r.free.pop().and_then(|slot| {
                    let at = slot * SLOT;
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
                        });
                    }
                    r.vq.kick();
                    Some(head)
                })
            };
            // Freeing memory is not for a spin lock's holder.
            for p in done {
                drop((p.backing, p.keep));
            }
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
        let answer = self.tag.coherent::<u8>(cmd.answer_len()).ok()?;
        answer.write_at::<u32>(0, 0);
        let head = self.submit(cmd, &[], None, Some(&answer))?;
        for _ in 0..TRIES {
            let mut done = Vec::new();
            let waiting = {
                let mut r = self.ring.lock();
                r.collect(&mut done);
                r.pending
                    .get(usize::from(head))
                    .is_some_and(Option::is_some)
            };
            drop(done);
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

impl Host for Control {
    fn send(
        &self,
        cmd: Command,
        backing: Vec<u8>,
        keep: Option<Arc<dyn Any + Send + Sync>>,
    ) -> bool {
        let ok = self.submit(cmd, &backing, keep, None).is_some();
        if !ok {
            bus::manager().log(format_args!("vtgpu: the device is not answering"));
        }
        ok
    }
}
