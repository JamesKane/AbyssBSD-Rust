// SPDX-License-Identifier: BSD-2-Clause
//! What a scanout shows: which of the device's resources stands for which
//! framebuffer, and the commands a commit sends.
//!
//! The device shows a copy of its own (a resource), made from the guest's
//! pages when asked. So a commit of a framebuffer, or a call that says its
//! pixels changed, is: copy to the resource, show it, flush. A resource is
//! made when its framebuffer is first shown, and freed by the first commit
//! after the framebuffer is gone. Nothing here waits for the device: a
//! plane's commit may not sleep, and the queue keeps the order.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;

use drm_fourcc::Fourcc;

use crate::proto::{self, Command, Rect};

/// What the host side is told through.
pub(crate) trait Host: Send + Sync {
    /// Queues `cmd`, followed by `backing` (the entries of
    /// [`Command::AttachBacking`]). `keep` is dropped once the device has
    /// answered. `false` if it could not be queued.
    fn send(
        &self,
        cmd: Command,
        backing: Vec<u8>,
        keep: Option<Arc<dyn Any + Send + Sync>>,
    ) -> bool;
}

/// A framebuffer's layout.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    pub format: Fourcc,
    /// Lines in the framebuffer.
    pub height: u32,
    /// Bytes from one line to the next.
    pub pitch: u32,
    /// Bytes from the buffer's start to the first pixel.
    pub offset: u32,
}

/// A framebuffer's memory: the address of each page, and what keeps them.
pub(crate) struct Memory {
    pub pages: Vec<u64>,
    pub keep: Arc<dyn Any + Send + Sync>,
}

struct Resource<F> {
    id: u32,
    /// The framebuffer it stands for.
    of: Weak<F>,
    /// The buffer's pages, which the device holds until the resource goes.
    keep: Arc<dyn Any + Send + Sync>,
}

/// One scanout's resources. `F` is the framebuffer.
pub(crate) struct Scanout<F> {
    number: u32,
    resources: Vec<Resource<F>>,
    /// The resource shown and the rectangle of it, or none.
    shown: Option<(u32, Rect)>,
    next_id: u32,
}

impl<F> core::fmt::Debug for Scanout<F> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Scanout")
            .field("number", &self.number)
            .field("resources", &self.resources.len())
            .field("shown", &self.shown)
            .finish()
    }
}

impl<F> Scanout<F> {
    #[must_use]
    pub(crate) fn new(number: u32) -> Self {
        Self {
            number,
            resources: Vec::new(),
            shown: None,
            next_id: 1,
        }
    }

    /// Shows the rectangle `rect` of framebuffer `fb`, reading its pixels
    /// again. `memory` is asked only the first time the framebuffer is
    /// shown. `false` if it cannot be shown.
    pub(crate) fn show(
        &mut self,
        host: &dyn Host,
        fb: &Arc<F>,
        layout: Layout,
        rect: Rect,
        memory: impl FnOnce() -> Option<Memory>,
    ) -> bool {
        // The resource's lines are the framebuffer's pitch: the device is
        // told no other stride.
        let width = layout.pitch / 4;
        let fits = layout.pitch.is_multiple_of(4)
            && rect.x.checked_add(rect.w).is_some_and(|r| r <= width)
            && rect
                .y
                .checked_add(rect.h)
                .is_some_and(|b| b <= layout.height);
        if !fits || rect.w == 0 || rect.h == 0 {
            return false;
        }
        let known = self
            .resources
            .iter()
            .find(|r| core::ptr::eq(r.of.as_ptr(), Arc::as_ptr(fb)))
            .map(|r| r.id);
        let Some(id) = known.or_else(|| self.create(host, fb, layout, width, memory)) else {
            return false;
        };
        let offset = u64::from(layout.offset)
            + u64::from(rect.y) * u64::from(layout.pitch)
            + u64::from(rect.x) * 4;
        host.send(
            Command::TransferToHost {
                resource: id,
                rect,
                offset,
            },
            Vec::new(),
            None,
        );
        if self.shown != Some((id, rect))
            && host.send(
                Command::SetScanout {
                    scanout: self.number,
                    resource: id,
                    rect,
                },
                Vec::new(),
                None,
            )
        {
            self.shown = Some((id, rect));
        }
        host.send(Command::Flush { resource: id, rect }, Vec::new(), None);
        self.reap(host);
        true
    }

    /// Shows the rectangle `rect` of the host's own resource `id` (a buffer
    /// the program made as a 3D resource): there is nothing to copy, the
    /// host has its pixels. `false` if the device would not be told.
    pub(crate) fn show_resource(&mut self, host: &dyn Host, id: u32, rect: Rect) -> bool {
        if rect.w == 0 || rect.h == 0 {
            return false;
        }
        if self.shown != Some((id, rect))
            && host.send(
                Command::SetScanout {
                    scanout: self.number,
                    resource: id,
                    rect,
                },
                Vec::new(),
                None,
            )
        {
            self.shown = Some((id, rect));
        }
        host.send(Command::Flush { resource: id, rect }, Vec::new(), None);
        self.reap(host);
        true
    }

    /// The scanout shows something else now (the console): nothing here is
    /// on it.
    pub(crate) fn forget_shown(&mut self) {
        self.shown = None;
    }

    /// Turns the scanout off.
    pub(crate) fn hide(&mut self, host: &dyn Host) {
        if self.shown.is_some()
            && host.send(
                Command::SetScanout {
                    scanout: self.number,
                    resource: 0,
                    rect: Rect::default(),
                },
                Vec::new(),
                None,
            )
        {
            self.shown = None;
        }
        self.reap(host);
    }

    fn create(
        &mut self,
        host: &dyn Host,
        fb: &Arc<F>,
        layout: Layout,
        width: u32,
        memory: impl FnOnce() -> Option<Memory>,
    ) -> Option<u32> {
        let format = proto::resource_format(layout.format)?;
        let memory = memory()?;
        let ranges = proto::ranges(&memory.pages, 4096);
        let entries = u32::try_from(ranges.len()).ok().filter(|&n| n > 0)?;
        let id = self.next_id;
        if !host.send(
            Command::Create2d {
                resource: id,
                format,
                width,
                height: layout.height,
            },
            Vec::new(),
            None,
        ) {
            return None;
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        if !host.send(
            Command::AttachBacking {
                resource: id,
                entries,
            },
            proto::encode_ranges(&ranges),
            Some(Arc::clone(&memory.keep)),
        ) {
            host.send(Command::Unref { resource: id }, Vec::new(), None);
            return None;
        }
        self.resources.push(Resource {
            id,
            of: Arc::downgrade(fb),
            keep: memory.keep,
        });
        Some(id)
    }

    /// Frees the resources whose framebuffers are gone.
    fn reap(&mut self, host: &dyn Host) {
        let shown = self.shown.map(|(id, _)| id);
        self.resources.retain(|r| {
            if r.of.strong_count() > 0 || shown == Some(r.id) {
                return true;
            }
            // The pages are kept until the device has let go of them.
            let detached = host.send(Command::DetachBacking { resource: r.id }, Vec::new(), None);
            !(detached
                && host.send(
                    Command::Unref { resource: r.id },
                    Vec::new(),
                    Some(Arc::clone(&r.keep)),
                ))
        });
    }
}
