// SPDX-License-Identifier: BSD-2-Clause
//! The console on the device's display. The kernel's console draws in
//! memory and says nothing when it has, and the device shows only what it
//! is told to copy: so the console has a framebuffer of its own here, a
//! resource the device shows, and a thread that has the device copy it
//! again a few times a second while the console is what is on the display.
//!
//! A program that takes the display (a compositor) turns the copying off;
//! when the last one quits, the console's resource is shown again
//! ([`DrmDriver::last_close`](drm::DrmDriver::last_close)).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use sched::WaitQueue;
use sync::SpinLock;
use vm::dma::DmaCoherent;

use crate::display::Host;
use crate::proto::{self, Command, Rect};
use crate::queue::Control;

/// The console's resource: a number the other resources, counted up from
/// 1, do not reach.
const RESOURCE: u32 = 0x4000_0000;
/// And the one a resize alternates with.
const RESOURCE_B: u32 = RESOURCE + 1;
/// How often the console is copied while it shows: 25 times a second.
const PERIOD_NS: u64 = 40_000_000;
/// The largest console framebuffer: the device's ranges are 32 bits long.
const MAX_BYTES: u64 = 1 << 31;

/// The console's framebuffer, at one size of the display.
pub(crate) struct Console {
    resource: u32,
    scanout: u32,
    width: u32,
    height: u32,
    /// Physical address of the first pixel.
    phys: u64,
    /// The framebuffer, which the console maps for good and the device
    /// reads until reset: never freed (a resize leaves the old one).
    _memory: DmaCoherent<u32>,
}

/// What shows the console: the framebuffer now in use (a resize makes a
/// new one), whether the console is what the display shows, and the thread
/// that has it copied.
pub(crate) struct State {
    current: SpinLock<Option<Arc<Console>>>,
    visible: AtomicBool,
    quit: AtomicBool,
    wake: WaitQueue,
}

impl State {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            current: SpinLock::new(None),
            visible: AtomicBool::new(true),
            quit: AtomicBool::new(false),
            wake: WaitQueue::new(),
        })
    }

    /// The framebuffer in use.
    pub(crate) fn get(&self) -> Option<Arc<Console>> {
        self.current.lock().clone()
    }

    /// `console` is the framebuffer now.
    pub(crate) fn set(&self, console: Arc<Console>) {
        *self.current.lock() = Some(console);
    }

    /// A program has the display: the console is not copied.
    pub(crate) fn hide(&self) {
        self.visible.store(false, Ordering::Release);
    }

    /// Whether the console is what the display shows.
    pub(crate) fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    /// Shows the console on its scanout again, and copies it now.
    pub(crate) fn show(&self, host: &dyn Host) {
        if let Some(c) = self.get() {
            c.show(host);
        }
        self.visible.store(true, Ordering::Release);
        self.wake.wake_all();
    }

    /// For a panic: copies the console now if the ring is free, with no
    /// wait and no allocation beyond the command's own.
    pub(crate) fn panic_copy(&self, host: &Control) {
        if self.is_visible()
            && let Some(c) = self.current.try_lock().and_then(|g| g.clone())
        {
            host.try_copy(c.resource, c.full());
        }
    }

    /// Ends the thread.
    pub(crate) fn stop(&self) {
        self.quit.store(true, Ordering::Release);
        self.wake.wake_all();
    }

    /// The thread: copies the console while it shows, until stopped.
    pub(crate) fn run(self: &Arc<Self>, host: Arc<Control>) {
        let me = Arc::clone(self);
        let spawned = sched::spawn("vtgpu-console", sched::Priority::KERNEL, move |s| {
            let sleep = bus::manager();
            while !me.quit.load(Ordering::Acquire) {
                if me.is_visible()
                    && let Some(c) = me.get()
                {
                    c.copy(&*host);
                }
                let _ = sleep.wait_timeout(
                    s,
                    &me.wake,
                    &mut || me.quit.load(Ordering::Acquire),
                    PERIOD_NS,
                );
            }
        });
        if spawned.is_err() {
            bus::manager().log(format_args!("vtgpu: the console thread did not start"));
        }
    }
}

impl core::fmt::Debug for Console {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Console({}x{})", self.width, self.height)
    }
}

impl Console {
    /// A framebuffer of `width` by `height`, made a resource and shown on
    /// `scanout`. `None` if any step failed.
    pub(crate) fn new(
        host: &Control,
        scanout: u32,
        width: u32,
        height: u32,
        other: Option<&Console>,
    ) -> Option<Arc<Self>> {
        // The two ids take turns, so the old resource goes after the new
        // one is on the display.
        let resource = match other {
            Some(o) if o.resource == RESOURCE => RESOURCE_B,
            _ => RESOURCE,
        };
        let bytes = u64::from(width) * u64::from(height) * 4;
        if bytes == 0 || bytes > MAX_BYTES {
            return None;
        }
        // Zeroed by the allocation: black.
        let memory = host.pixels(usize::try_from(bytes / 4).ok()?)?;
        let bus = memory.bus_addr();
        let pages: Vec<u64> = (0..memory.size_bytes() / 4096)
            .map(|i| bus + i * 4096)
            .collect();
        let ranges = proto::ranges(&pages, 4096);
        let entries = u32::try_from(ranges.len()).ok()?;
        let format = proto::resource_format(drm_fourcc::format::XRGB8888)?;
        let full = Rect {
            x: 0,
            y: 0,
            w: width,
            h: height,
        };
        let sent = host.send(
            Command::Create2d {
                resource,
                format,
                width,
                height,
            },
            Vec::new(),
            None,
        ) && host.send(
            Command::AttachBacking { resource, entries },
            proto::encode_ranges(&ranges),
            None,
        ) && host.send(
            Command::SetScanout {
                scanout,
                resource,
                rect: full,
            },
            Vec::new(),
            None,
        );
        if !sent {
            return None;
        }
        let phys = memory.phys_addr();
        // The old framebuffer's resource goes: the device lets go of its pages.
        if let Some(o) = other {
            host.send(
                Command::DetachBacking {
                    resource: o.resource,
                },
                Vec::new(),
                None,
            );
            host.send(
                Command::Unref {
                    resource: o.resource,
                },
                Vec::new(),
                None,
            );
        }
        Some(Arc::new(Self {
            resource,
            scanout,
            width,
            height,
            phys,
            _memory: memory,
        }))
    }

    /// Physical address, width and height of the framebuffer.
    pub(crate) fn frame(&self) -> (u64, u32, u32) {
        (self.phys, self.width, self.height)
    }

    pub(crate) fn full(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        }
    }

    /// Has the device copy the framebuffer again and show it.
    pub(crate) fn copy(&self, host: &dyn Host) {
        let rect = self.full();
        host.send(
            Command::TransferToHost {
                resource: self.resource,
                rect,
                offset: 0,
            },
            Vec::new(),
            None,
        );
        host.send(
            Command::Flush {
                resource: self.resource,
                rect,
            },
            Vec::new(),
            None,
        );
    }

    /// Shows the framebuffer on the scanout and copies it.
    fn show(&self, host: &dyn Host) {
        host.send(
            Command::SetScanout {
                scanout: self.scanout,
                resource: self.resource,
                rect: self.full(),
            },
            Vec::new(),
            None,
        );
        self.copy(host);
    }
}
