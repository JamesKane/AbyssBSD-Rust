// SPDX-License-Identifier: BSD-2-Clause
//! The kernel's side of the Direct Rendering Manager core (`sys/drm`): the caller's memory
//! for requests that carry pointers, the page pool buffers draw on, and
//! the console for what the core refuses.

use abi::errno::Errno;

/// User memory, for `VERSION`'s name buffers.
struct UserCopies;

impl drm::UserMemory for UserCopies {
    fn copy_in(&self, dst: &mut [u8], src: u64) -> Result<(), Errno> {
        crate::uaccess::copy_in(dst, src).map_err(|_| Errno::EFAULT)
    }

    fn copy_out(&self, dst: u64, src: &[u8]) -> Result<(), Errno> {
        crate::uaccess::copy_out(dst, src).map_err(|_| Errno::EFAULT)
    }
}

/// A frame timer: a softclock callout, so its handler runs in thread
/// context and may take sleeping locks.
struct FrameTimer(core::pin::Pin<alloc::boxed::Box<crate::softclock::Callout>>);

impl drm::Ticker for FrameTimer {
    fn arm(&self, delay_ns: u64, f: fn(&sched::Sleepable, usize), arg: usize) {
        self.0.as_ref().reset(delay_ns, f, arg);
    }

    fn cancel(&self) {
        self.0.stop();
    }
}

/// Gives the core its environment; before a display driver registers.
pub(crate) fn init() {
    drm::init(drm::Env {
        user: &UserCopies,
        caller: || drm::Caller {
            pid: crate::proc::Process::with_current(|p| p.pid()).unwrap_or(0),
            superuser: crate::fs::priv_check(crate::cred::Priv::Driver).is_ok(),
        },
        pages: crate::mm::space::page_ops(),
        log: |args| kprintln!("{args}"),
        now_ns: crate::time::now_ns,
        ticker: || alloc::boxed::Box::new(FrameTimer(crate::softclock::Callout::new())),
        export_dmabuf: crate::syscall::dmabuf::export,
        import_dmabuf: crate::syscall::dmabuf::import,
        export_syncfile: crate::syscall::dmabuf::export_syncfile,
        import_syncfile: crate::syscall::dmabuf::import_syncfile,
        export_syncobj: crate::syscall::dmabuf::export_syncobj,
        import_syncobj: crate::syscall::dmabuf::import_syncobj,
        import_eventfd: crate::syscall::dmabuf::import_eventfd,
    });
}
