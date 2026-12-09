// SPDX-License-Identifier: BSD-2-Clause
//! The hardware cursor: the device draws a 64 by 64 image over the display
//! and moves it without the display being redrawn (virtio 1.2 §5.7.6.10).
//! The image is a resource of its own, made on the control queue; the
//! cursor queue says which one is shown and where.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, Ordering};

use abi::errno::Errno;
use drm::kms::{Fb, PlaneHw, PlaneUpdate, PropKind, PropSpec};
use drm_fourcc::{Fourcc, format};
use sync::SpinLock;

use crate::display::Host;
use crate::proto::{self, Command, Rect};
use crate::queue::Control;

/// The device's cursor is this many pixels on each side.
pub(crate) const SIZE: u32 = 64;
/// The first of the cursor images' resource numbers.
const FIRST: u32 = 0x2000_0000;

const HOT: PropKind = PropKind::SignedRange {
    min: i32::MIN as i64,
    max: i32::MAX as i64,
};
const PROPERTIES: [PropSpec; 2] = [
    PropSpec {
        name: "HOTSPOT_X",
        kind: HOT,
        default: 0,
        immutable: false,
    },
    PropSpec {
        name: "HOTSPOT_Y",
        kind: HOT,
        default: 0,
        immutable: false,
    },
];

/// The image on show.
struct Image {
    fb: Weak<Fb>,
    resource: u32,
    hot: (i32, i32),
    /// The image's pages, which the device holds until the resource goes.
    keep: Arc<dyn Any + Send + Sync>,
}

/// The cursor plane of the one scanout.
pub(crate) struct Cursor {
    scanout: u32,
    /// Where images are made.
    control: Arc<Control>,
    /// Where the cursor is shown and moved.
    queue: Arc<Control>,
    shown: SpinLock<Option<Image>>,
    next: AtomicU32,
}

impl Cursor {
    pub(crate) fn new(scanout: u32, control: Arc<Control>, queue: Arc<Control>) -> Self {
        Self {
            scanout,
            control,
            queue,
            shown: SpinLock::new(None),
            next: AtomicU32::new(FIRST),
        }
    }

    /// Makes `fb`'s image a resource, finished when this returns; with what
    /// keeps its pages.
    fn make(&self, fb: &Arc<Fb>) -> Option<(u32, Arc<dyn Any + Send + Sync>)> {
        let gem = fb.gems[0].as_ref()?;
        let (pages, keep) = c_backing(&self.control, gem)?;
        let ranges = proto::ranges(&pages, 4096);
        let entries = u32::try_from(ranges.len()).ok().filter(|&n| n > 0)?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let full = Rect {
            x: 0,
            y: 0,
            w: SIZE,
            h: SIZE,
        };
        let c = &*self.control;
        if !c.send(
            Command::Create2d {
                resource: id,
                format: proto::resource_format(format::ARGB8888)?,
                width: SIZE,
                height: SIZE,
            },
            Vec::new(),
            None,
        ) {
            return None;
        }
        let ok = c.send(
            Command::AttachBacking {
                resource: id,
                entries,
            },
            proto::encode_ranges(&ranges),
            Some(Arc::clone(&keep)),
        ) && c.send(
            Command::TransferToHost {
                resource: id,
                rect: full,
                offset: u64::from(fb.offsets[0]),
            },
            Vec::new(),
            None,
        );
        if !ok {
            c.send(Command::Unref { resource: id }, Vec::new(), None);
            return None;
        }
        // The two queues are not ordered with each other: the image is
        // there before the cursor queue is told to show it.
        c.ask(Command::Flush {
            resource: id,
            rect: full,
        })?;
        Some((id, keep))
    }

    /// Gives an old image's resource back; its pages are kept until the
    /// device has answered (behind an IOMMU they are unmapped when the
    /// last holder lets go).
    fn free(&self, old: Image) {
        self.control.send(
            Command::DetachBacking {
                resource: old.resource,
            },
            Vec::new(),
            None,
        );
        self.control.send(
            Command::Unref {
                resource: old.resource,
            },
            Vec::new(),
            Some(old.keep),
        );
    }

    fn hide(&self) {
        let old = self.shown.lock().take();
        if let Some(old) = old {
            self.queue.send(
                Command::UpdateCursor {
                    scanout: self.scanout,
                    x: 0,
                    y: 0,
                    resource: 0,
                    hot_x: 0,
                    hot_y: 0,
                },
                Vec::new(),
                None,
            );
            self.free(old);
        }
    }
}

fn c_backing(
    c: &Control,
    gem: &Arc<drm::gem::Gem>,
) -> Option<(Vec<u64>, Arc<dyn core::any::Any + Send + Sync>)> {
    c.backing(gem)
}

/// The hot spot a commit carries (the plane's properties, in the order of
/// [`PROPERTIES`]).
fn hot_of(u: &PlaneUpdate<'_>) -> (i32, i32) {
    let get = |i: usize| {
        u.new
            .extra
            .get(i)
            .map_or(0, |v| i32::try_from(v.cast_signed()).unwrap_or(0))
    };
    (get(0), get(1))
}

pub(crate) struct CursorPlane(pub(crate) Arc<Cursor>);

impl PlaneHw for CursorPlane {
    fn formats(&self) -> &[Fourcc] {
        &[format::ARGB8888]
    }

    fn properties(&self) -> &[PropSpec] {
        &PROPERTIES
    }

    fn check(&self, u: &PlaneUpdate<'_>) -> Result<(), Errno> {
        // The device has one size of cursor.
        match u.fb {
            Some(fb) if fb.width != SIZE || fb.height != SIZE => Err(Errno::EINVAL),
            _ => Ok(()),
        }
    }

    fn commit(&self, u: &PlaneUpdate<'_>) {
        let c = &*self.0;
        let Some(fb) = u.fb.filter(|_| u.visible.shown) else {
            c.hide();
            return;
        };
        let hot = hot_of(u);
        let (x, y) = (u.new.dst.x, u.new.dst.y);
        let same = c
            .shown
            .lock()
            .as_ref()
            .is_some_and(|s| core::ptr::eq(s.fb.as_ptr(), Arc::as_ptr(fb)) && s.hot == hot);
        if same {
            c.queue.send(
                Command::MoveCursor {
                    scanout: c.scanout,
                    x,
                    y,
                },
                Vec::new(),
                None,
            );
            return;
        }
        let Some((resource, keep)) = c.make(fb) else {
            return;
        };
        c.queue.send(
            Command::UpdateCursor {
                scanout: c.scanout,
                x,
                y,
                resource,
                hot_x: hot.0,
                hot_y: hot.1,
            },
            Vec::new(),
            None,
        );
        let old = c.shown.lock().replace(Image {
            fb: Arc::downgrade(fb),
            resource,
            hot,
            keep,
        });
        if let Some(old) = old {
            c.free(old);
        }
    }
}
