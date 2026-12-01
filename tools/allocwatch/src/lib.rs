// SPDX-License-Identifier: BSD-2-Clause
//! An allocator for host tests of code that must not ask the kernel's heap
//! for large blocks: it needs contiguous pages for one, which short memory
//! does not have. A test binary installs [`Watched`] as its global
//! allocator; each thread's requests are then noted, and refused where a
//! test says.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

std::thread_local! {
    /// The largest request this thread has made since [`watch`] began.
    static LARGEST: Cell<usize> = const { Cell::new(0) };
    /// Requests of this thread past this many bytes fail.
    static REFUSE_PAST: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// The system's allocator, watched.
#[derive(Clone, Copy, Debug)]
pub struct Watched;

/// Notes a request for `size` bytes; whether it may be met.
fn note(size: usize) -> bool {
    let _ = LARGEST.try_with(|l| l.set(l.get().max(size)));
    REFUSE_PAST.try_with(|r| size <= r.get()).unwrap_or(true)
}

// SAFETY: the system allocator's memory, or null (an allocation that
// failed).
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Watched {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !note(layout.size()) {
            return core::ptr::null_mut();
        }
        // SAFETY: the caller's contract is `System`'s.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        // SAFETY: as above.
        unsafe { System.dealloc(p, layout) }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        if !note(new) {
            return core::ptr::null_mut();
        }
        // SAFETY: as above.
        unsafe { System.realloc(p, layout, new) }
    }
}

/// The largest request `f` makes on this thread.
pub fn watch(f: impl FnOnce()) -> usize {
    LARGEST.set(0);
    f();
    LARGEST.get()
}

/// Runs `f` with this thread's requests past `limit` bytes failing. `f`
/// must not panic.
pub fn refusing_past(limit: usize, f: impl FnOnce()) {
    REFUSE_PAST.set(limit);
    f();
    REFUSE_PAST.set(usize::MAX);
}
