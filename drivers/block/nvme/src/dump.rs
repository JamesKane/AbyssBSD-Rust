// SPDX-License-Identifier: BSD-2-Clause
//! The queue pair a panic's dump uses (docs/DUMP.md §5).
//!
//! The dump takes nothing the running kernel uses. At attach the controller is asked for one
//! queue pair more than the I/O queues need, and that pair is kept for dumps if it was granted
//! beyond them: the I/O queues are what they would have been without it. When a dump device is
//! configured (`dumpon`, in a thread that may sleep) the pair is created with its completion
//! interrupts off, together with a bounce buffer and the PRP list for it, all coherent memory
//! mapped once. In a panic [`Target::write`] copies into the buffer, submits one command and polls
//! for its completion with a deadline: no allocation, no sleeping lock, no waiting for a lock.
//!
//! A controller reset deletes every queue, so [`Controller::disable_queues`] marks the dump queue
//! unusable and [`Controller::restart`] creates it again before marking it usable.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use sched::Sleepable;
use storage::dump::{DumpError, DumpTarget};
use sync::SpinLock;
use vm::dma::DmaCoherent;

use crate::{
    ADMIN_CREATE_CQ, ADMIN_CREATE_SQ, CSTS_CFS, CSTS_RDY, Command, Controller, GONE, IO_FLUSH,
    IO_WRITE, PAGE, Rings,
};

/// The bounce buffer's size: the most one command writes.
pub(crate) const BOUNCE: usize = 64 * 1024;
/// Entries in the dump queue's rings.
const ENTRIES: u16 = 16;
/// How long one command may take.
const COMMAND_NS: u64 = 5_000_000_000;
/// The polling loops' bound when the clock is not running.
const SPIN_BOUND: u64 = 200_000_000;

/// The dump queue pair and what goes with it.
pub(crate) struct DumpQueue {
    id: u16,
    rings: SpinLock<Rings>,
    bounce: DmaCoherent<u8>,
    /// Bus addresses of the bounce buffer's pages from the second on, for PRP2.
    prp_list: DmaCoherent<u64>,
    /// The controller has the queue, and it may be used.
    usable: AtomicBool,
}

/// `Create I/O Completion Queue` for the dump queue: contiguous, interrupts **off**.
fn create_cq(q: &DumpQueue, cq: u64) -> Command {
    Command {
        opcode: ADMIN_CREATE_CQ,
        prp1: cq,
        cdw10: u32::from(ENTRIES - 1) << 16 | u32::from(q.id),
        cdw11: 0b01,
        ..Command::default()
    }
}

/// `Create I/O Submission Queue` for the dump queue.
fn create_sq(q: &DumpQueue, sq: u64) -> Command {
    Command {
        opcode: ADMIN_CREATE_SQ,
        prp1: sq,
        cdw10: u32::from(ENTRIES - 1) << 16 | u32::from(q.id),
        cdw11: u32::from(q.id) << 16 | 1,
        ..Command::default()
    }
}

/// PRP2 for a transfer of `len` bytes from the start of the bounce buffer, whose first page is
/// at `base` and whose list is at `list`.
fn prp2(base: u64, list: u64, len: usize) -> u64 {
    if len <= PAGE {
        0
    } else if len <= 2 * PAGE {
        base + PAGE as u64
    } else {
        list
    }
}

impl Controller {
    /// Makes the dump queue (once), on the spare pair the controller granted at attach, under
    /// the admin lock; `None` with a line saying why if it cannot.
    fn dump_queue(&self, s: &Sleepable) -> Option<Arc<DumpQueue>> {
        let id = self.spare.load(Ordering::Acquire);
        if id == 0 {
            self.log(format_args!("no spare queue pair for dumps"));
            return None;
        }
        let mut admin = self.admin.lock(s);
        if let Some(q) = self.dump.lock().clone() {
            return Some(q);
        }
        let made = (|| {
            let rings = Rings::new(&self.rings_tag, ENTRIES).ok()?;
            let bounce = self.rings_tag.coherent::<u8>(BOUNCE).ok()?;
            let prp_list = self.rings_tag.coherent::<u64>(BOUNCE / PAGE).ok()?;
            for i in 1..BOUNCE / PAGE {
                prp_list.write(i - 1, bounce.bus_addr() + (i * PAGE) as u64);
            }
            Some(DumpQueue {
                id,
                rings: SpinLock::new(rings),
                bounce,
                prp_list,
                usable: AtomicBool::new(false),
            })
        })();
        let Some(q) = made else {
            self.log(format_args!("no memory for the dump queue"));
            return None;
        };
        let t = self.admin_timeout_ms();
        let (cq, sq) = {
            let r = q.rings.lock();
            (r.cq.bus_addr(), r.sq.bus_addr())
        };
        if admin.run(&self.regs, s, &create_cq(&q, cq), t).is_err()
            || admin.run(&self.regs, s, &create_sq(&q, sq), t).is_err()
        {
            self.log(format_args!("creating the dump queue failed"));
            return None;
        }
        q.usable.store(true, Ordering::Release);
        let q = Arc::new(q);
        *self.dump.lock() = Some(Arc::clone(&q));
        self.log(format_args!("dump queue {id} ready"));
        Some(q)
    }

    /// A reset deleted the dump queue: it may not be used until [`Controller::restart_dump`].
    pub(crate) fn disable_dump(&self) {
        if let Some(q) = self.dump.lock().as_ref() {
            q.usable.store(false, Ordering::Release);
        }
    }

    /// Creates the dump queue again after a reset, with the admin lock held by the caller.
    pub(crate) fn restart_dump(&self, s: &Sleepable, admin: &mut crate::Admin) {
        let Some(q) = self.dump.lock().clone() else {
            return;
        };
        let (cq, sq) = {
            let mut r = q.rings.lock();
            r.reset();
            (r.cq.bus_addr(), r.sq.bus_addr())
        };
        let t = self.admin_timeout_ms();
        if admin.run(&self.regs, s, &create_cq(&q, cq), t).is_err()
            || admin.run(&self.regs, s, &create_sq(&q, sq), t).is_err()
        {
            self.log(format_args!(
                "the dump queue was not recreated after the reset"
            ));
            return;
        }
        q.usable.store(true, Ordering::Release);
    }
}

/// What a namespace's disk hands the dump device.
pub(crate) struct Target {
    ctrl: Arc<Controller>,
    queue: Arc<DumpQueue>,
    nsid: u32,
    shift: u32,
}

/// The dump target of namespace `nsid`, if the controller has a spare queue pair.
pub(crate) fn target(
    ctrl: &Arc<Controller>,
    s: &Sleepable,
    nsid: u32,
    shift: u32,
) -> Option<Box<dyn DumpTarget>> {
    let queue = ctrl.dump_queue(s)?;
    Some(Box::new(Target {
        ctrl: Arc::clone(ctrl),
        queue,
        nsid,
        shift,
    }))
}

impl Target {
    /// One command on the dump queue, polled to its completion. Nothing here allocates, sleeps
    /// or waits for a lock.
    fn run(&self, opcode: u8, lba: u64, len: usize, data: Option<&[u8]>) -> Result<(), DumpError> {
        let (ctrl, q) = (&self.ctrl, &self.queue);
        let fault = crate::fault::dump_fault();
        if !q.usable.load(Ordering::Acquire)
            || ctrl.failed.load(Ordering::Acquire)
            || fault == crate::fault::DumpFault::Failed
        {
            return Err(DumpError::NotReady);
        }
        let csts = ctrl.regs.csts();
        if csts == GONE || csts & CSTS_CFS != 0 || csts & CSTS_RDY == 0 {
            return Err(DumpError::NotReady);
        }
        let mut rings = q.rings.try_lock().ok_or(DumpError::NotReady)?;
        let blocks = len >> self.shift;
        if len > BOUNCE || !len.is_multiple_of(1 << self.shift) {
            return Err(DumpError::Bounds);
        }
        if let Some(d) = data {
            q.bounce.copy_from_slice(0, d);
        }
        let base = q.bounce.bus_addr();
        let c = Command {
            opcode,
            nsid: self.nsid,
            prp1: if len == 0 { 0 } else { base },
            prp2: prp2(base, q.prp_list.bus_addr(), len),
            cdw10: lba as u32,
            cdw11: (lba >> 32) as u32,
            cdw12: (blocks as u32).saturating_sub(1),
            ..Command::default()
        };
        // One command at a time: its ID is always 0.
        rings.push(&c, 0);
        ctrl.regs.sq_doorbell(q.id, rings.tail);
        let start = sched::now_ns();
        let mut spins = 0u64;
        loop {
            // An injected controller that never answers: the completion is never taken.
            if fault != crate::fault::DumpFault::NoAnswer
                && let Some(cpl) = rings.pop()
            {
                ctrl.regs.cq_doorbell(q.id, rings.head);
                return if cpl.status == 0 {
                    Ok(())
                } else {
                    Err(DumpError::Io(cpl.status))
                };
            }
            if ctrl.regs.csts() == GONE {
                return Err(DumpError::NotReady);
            }
            spins += 1;
            let now = sched::now_ns();
            let late = if start == 0 || now == 0 {
                spins > SPIN_BOUND
            } else {
                now.saturating_sub(start) > COMMAND_NS
            };
            if late {
                // The controller holds a command we cannot take back.
                q.usable.store(false, Ordering::Release);
                return Err(DumpError::Timeout);
            }
            hal::spin_hint();
        }
    }
}

impl DumpTarget for Target {
    fn write(&self, lba: u64, data: &[u8]) -> Result<(), DumpError> {
        if data.is_empty() {
            return Err(DumpError::Bounds);
        }
        self.run(IO_WRITE, lba, data.len(), Some(data))
    }

    fn flush(&self) -> Result<(), DumpError> {
        self.run(IO_FLUSH, 0, 0, None)
    }

    fn device(&self) -> Option<bus::DeviceId> {
        Some(self.ctrl.node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prp2_follows_the_size() {
        assert_eq!(prp2(0x10000, 0x90000, 512), 0);
        assert_eq!(prp2(0x10000, 0x90000, PAGE), 0);
        assert_eq!(prp2(0x10000, 0x90000, PAGE + 512), 0x10000 + PAGE as u64);
        assert_eq!(prp2(0x10000, 0x90000, 2 * PAGE), 0x10000 + PAGE as u64);
        assert_eq!(prp2(0x10000, 0x90000, 2 * PAGE + 512), 0x90000);
        assert_eq!(prp2(0x10000, 0x90000, BOUNCE), 0x90000);
    }
}
