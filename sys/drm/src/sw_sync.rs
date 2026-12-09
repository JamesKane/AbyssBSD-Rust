// SPDX-License-Identifier: BSD-2-Clause
//! `/dev/sw_sync`: timelines that a program advances by hand, and fences
//! that finish when a timeline reaches a number. It is how tests give the
//! synchronisation objects and sync files fences they control (igt's
//! `sw_sync`); Linux has it in its debugging file system, and only root may
//! open it here too.
//!
//! Opening makes a timeline, at 0. `CREATE_FENCE` (`_IOWR('W', 0, 40)`)
//! gives back a sync file for the fence at a number; `INC` (`_IOW('W', 1, 4)`)
//! moves the timeline on, finishing the fences it passes. Closing the file
//! finishes every fence left on it.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use abi::errno::Errno;
use sched::Sleepable;
use sync::{Once, SpinLock};
use vfs::CharDevice;
use vfs::event::Wake;

use crate::SyncFile;
use crate::syncobj::Fence;

/// `_IOWR('W', 0, 40)`: value in, a name, the new descriptor out.
pub(crate) const CREATE_FENCE: u32 = 0xc028_5700;
/// `_IOW('W', 1, 4)`.
pub(crate) const INC: u32 = 0x8004_5701;
/// Bytes of `struct sw_sync_create_fence_data`.
const CREATE_LEN: usize = 40;
/// Where its descriptor is.
const FD_AT: usize = 36;
/// Fences one timeline may have outstanding.
const MAX_FENCES: usize = 4096;

/// What a timeline and its fences share.
struct State {
    value: AtomicU32,
    /// The timeline's file closed: every fence is finished.
    closed: AtomicBool,
    pending: SpinLock<Vec<Weak<Point>>>,
}

/// A fence at a number of a timeline.
struct Point {
    seqno: u32,
    state: Arc<State>,
    waiters: SpinLock<Vec<Arc<dyn Wake>>>,
}

impl Fence for Point {
    fn signaled(&self) -> bool {
        self.state.closed.load(Ordering::Acquire)
            // Numbers wrap: a fence is finished once the timeline is at or
            // past it by less than half the range.
            || self.state.value.load(Ordering::Acquire).wrapping_sub(self.seqno).cast_signed() >= 0
    }

    fn register(&self, w: &Arc<dyn Wake>) {
        self.waiters.lock().push(Arc::clone(w));
    }
}

impl State {
    /// Wakes the waiters of the fences that are finished now.
    fn finish_passed(&self) {
        let points: Vec<Arc<Point>> = {
            let mut p = self.pending.lock();
            p.retain(|w| w.strong_count() > 0);
            p.iter().filter_map(Weak::upgrade).collect()
        };
        for point in points.iter().filter(|p| p.signaled()) {
            // Woken outside the lock: a waiter looks at the fence again.
            let waiters = core::mem::take(&mut *point.waiters.lock());
            for w in waiters {
                w.wake();
            }
        }
    }
}

/// One open of `/dev/sw_sync`.
struct Timeline(Arc<State>);

impl Drop for Timeline {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
        self.0.finish_passed();
    }
}

impl CharDevice for Timeline {
    fn ioctl_file(
        &self,
        s: &Sleepable,
        req: u32,
        arg: &mut [u8],
        _fflag: u32,
    ) -> Result<usize, Errno> {
        match req {
            CREATE_FENCE => {
                if arg.len() < CREATE_LEN {
                    return Err(Errno::EINVAL);
                }
                let seqno = u32::from_le_bytes([arg[0], arg[1], arg[2], arg[3]]);
                let env = crate::env().ok_or(Errno::ENXIO)?;
                let point = Arc::new(Point {
                    seqno,
                    state: Arc::clone(&self.0),
                    waiters: SpinLock::new(Vec::new()),
                });
                {
                    let mut p = self.0.pending.lock();
                    p.retain(|w| w.strong_count() > 0);
                    if p.len() >= MAX_FENCES {
                        return Err(Errno::ENOMEM);
                    }
                    p.push(Arc::downgrade(&point));
                }
                let fence: Arc<dyn Fence> = point;
                let fd = (env.export_syncfile)(s, SyncFile::new(alloc::vec![fence]), true)?;
                arg[FD_AT..FD_AT + 4].copy_from_slice(&fd.to_le_bytes());
                Ok(0)
            }
            INC => {
                if arg.len() < 4 {
                    return Err(Errno::EINVAL);
                }
                let count = u32::from_le_bytes([arg[0], arg[1], arg[2], arg[3]]);
                self.0.value.fetch_add(count, Ordering::AcqRel);
                self.0.finish_passed();
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
        }
    }
}

/// The node: each open is a timeline of its own.
pub(crate) struct Node;

impl CharDevice for Node {
    fn instance(&self, _: &Sleepable) -> Result<Option<Arc<dyn CharDevice>>, Errno> {
        let state = Arc::new(State {
            value: AtomicU32::new(0),
            closed: AtomicBool::new(false),
            pending: SpinLock::new(Vec::new()),
        });
        let open: Arc<dyn CharDevice> = Arc::new(Timeline(state));
        Ok(Some(open))
    }
}

/// Makes `/dev/sw_sync`, once (with the first card, when devfs is there).
pub(crate) fn register() {
    static MADE: Once<()> = Once::new();
    // `set` succeeds for the first caller only.
    if MADE.set(()).is_ok() {
        let _ = vfs::devices::make_dev(b"sw_sync", 0o600, 0, 0, Arc::new(Node));
    }
}
