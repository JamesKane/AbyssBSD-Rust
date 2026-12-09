// SPDX-License-Identifier: BSD-2-Clause
//! The virtio GPU (`vtgpu`), two dimensional: kernel mode setting over a
//! device that shows copies of the guest's buffers.
//!
//! It is the display of a virtual machine given `virtio-gpu`, as a
//! `/dev/dri/card<N>` named `virtio_gpu`, which is the name Mesa picks its
//! driver by. One scanout: the first the device has enabled. It has the
//! console on the display, resizes (the device's configuration change, told
//! to programs as a hot plug), the hardware cursor (the cursor queue and a
//! cursor plane with hot spot properties), and buffers behind an IOMMU.
//! The 3D commands are not here yet.
//!
//! FreeBSD's `virtio_gpu(4)` drives the same device for the console only;
//! the specification is the reference (virtio 1.2 §5.7), and FreeBSD's
//! graphics ports give the user interface.
//!
//! Behavior reference: `docs/GRAPHICS.md` §9.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use abi::drm::{
    DRM_MODE_CONNECTOR_VIRTUAL, DRM_MODE_ENCODER_VIRTUAL, DRM_MODE_TYPE_DRIVER,
    DRM_MODE_TYPE_PREFERRED,
};
use abi::errno::Errno;
use bus::{
    AttachCx, AttachError, Driver, DriverDecl, Ident, Ids, IrqLine, StartCx, StopCx, StopReason,
};
use devtree::ids::VirtioId;
use drm::kms::{
    Connection, ConnectorHw, CrtcHw, EncoderHw, Fb, Kms, KmsLimits, PlaneHw, PlaneKind, PlaneUpdate,
};
use drm::{Card, DriverInfo, DrmDriver, DumbLimits, KmsBuilder};
use drm_fourcc::{Fourcc, format};
use irq::Filter;
use kms_check::Mode;
use sched::{IrqCx, Sleepable};
use sync::SpinLock;
use virtio::{VirtioDevice, device_type};
use vm::dma::DmaConstraints;

mod console;
mod cursor;
mod display;
mod dri;
pub mod proto;
mod queue;
mod region;
mod render3d;

use display::{Layout, Memory, Scanout};
use proto::{Command, Rect};
use queue::Control;

/// Entries wanted in the control queue.
const QUEUE: u16 = 256;

/// Entries wanted in the cursor queue.
const CURSOR_QUEUE: u16 = 16;

/// The largest display offered.
const MAX_SIZE: u32 = 8192;

const FORMATS: &[Fourcc] = &[
    format::XRGB8888,
    format::ARGB8888,
    format::XBGR8888,
    format::ABGR8888,
];

/// The screen, shared by the objects.
struct Screen {
    host: Arc<Control>,
    /// The scanout's number.
    number: u32,
    /// The size the device gives it, which a resize changes.
    width: AtomicU32,
    height: AtomicU32,
    edid: SpinLock<Option<Vec<u8>>>,
    /// The scanout's resources, taken out while a commit uses them: the
    /// core lets one commit at a time reach a card, and sending may
    /// allocate, which no spin lock's holder does.
    scanout: SpinLock<Option<Box<Scanout<Fb>>>>,
    /// The console on this display.
    console: Arc<console::State>,
}

struct Crtc;
impl CrtcHw for Crtc {}

struct Plane(Arc<Screen>);

impl PlaneHw for Plane {
    fn formats(&self) -> &[Fourcc] {
        FORMATS
    }

    fn check(&self, u: &PlaneUpdate<'_>) -> Result<(), Errno> {
        // A scanout shows one rectangle of one resource, from its corner.
        if u.visible.shown && (u.visible.dst.x != 0 || u.visible.dst.y != 0) {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    fn commit(&self, u: &PlaneUpdate<'_>) {
        // A program has the display: the console stops being copied.
        self.0.console.hide();
        let Some(mut scanout) = self.0.scanout.lock().take() else {
            return;
        };
        match u.fb.filter(|_| u.visible.shown) {
            None => scanout.hide(&*self.0.host),
            Some(fb) => {
                if let Some(gem) = fb.gems[0].as_ref() {
                    let v = u.visible;
                    let layout = Layout {
                        format: fb.format,
                        height: fb.height,
                        pitch: fb.pitches[0],
                        offset: fb.offsets[0],
                    };
                    let rect = Rect {
                        x: v.src.x >> 16,
                        y: v.src.y >> 16,
                        w: v.dst.w,
                        h: v.dst.h,
                    };
                    if let Some(id) = render3d::host_resource(gem) {
                        scanout.show_resource(&*self.0.host, id, rect);
                    } else {
                        scanout.show(&*self.0.host, fb, layout, rect, || {
                            let (pages, keep) = self.0.host.backing(gem)?;
                            Some(Memory { pages, keep })
                        });
                    }
                }
            }
        }
        *self.0.scanout.lock() = Some(scanout);
    }
}

struct Encoder;
impl EncoderHw for Encoder {
    fn kind(&self) -> u32 {
        DRM_MODE_ENCODER_VIRTUAL
    }
}

struct Connector(Arc<Screen>);

/// The mode of a virtual display: its size at 60 hertz with no blanking,
/// as there is no scan to time.
fn mode_of(width: u32, height: u32) -> Mode {
    let side = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
    let (w, h) = (side(width), side(height));
    let khz = u64::from(width) * u64::from(height) * 60 / 1000;
    Mode {
        clock_khz: u32::try_from(khz).unwrap_or(u32::MAX),
        hdisplay: w,
        hsync_start: w,
        hsync_end: w,
        htotal: w,
        vdisplay: h,
        vsync_start: h,
        vsync_end: h,
        vtotal: h,
        kind: DRM_MODE_TYPE_PREFERRED | DRM_MODE_TYPE_DRIVER,
        ..Mode::default()
    }
}

impl ConnectorHw for Connector {
    fn kind(&self) -> u32 {
        DRM_MODE_CONNECTOR_VIRTUAL
    }

    fn detect(&self) -> Connection {
        Connection::Connected
    }

    fn modes(&self) -> Vec<Mode> {
        alloc::vec![mode_of(
            self.0.width.load(Ordering::Acquire),
            self.0.height.load(Ordering::Acquire),
        )]
    }

    fn edid(&self) -> Option<Vec<u8>> {
        self.0.edid.lock().clone()
    }
}

/// The card.
struct GpuCard {
    kms: Kms,
    screen: Arc<Screen>,
    /// The 3D requests, if the host has them: the card then also has a
    /// render node.
    three: Option<Arc<render3d::ThreeD>>,
}

impl DrmDriver for GpuCard {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "virtio_gpu",
            desc: "virtio GPU",
            date: "0",
            major: 0,
            minor: 1,
            patch: 0,
        }
    }

    fn kms(&self) -> Option<&Kms> {
        Some(&self.kms)
    }

    fn render(&self) -> bool {
        self.three.is_some()
    }

    fn ioctl_cx(&self, cx: &drm::IoctlCx<'_>, nr: u8, arg: &mut [u8]) -> Result<usize, Errno> {
        match &self.three {
            Some(t) => t.ioctl(cx, nr, arg),
            None => Err(Errno::ENOTTY),
        }
    }

    fn file_closed(&self, file: u64) {
        if let Some(t) = &self.three {
            t.file_closed(file);
        }
    }

    fn last_close(&self) {
        // Nobody drives the display: the console is shown again.
        if self.screen.console.get().is_none() {
            return;
        }
        let taken = self.screen.scanout.lock().take();
        self.screen.console.show(&*self.screen.host);
        if let Some(mut scanout) = taken {
            scanout.forget_shown();
            *self.screen.scanout.lock() = Some(scanout);
        }
    }

    fn panic_restore(&self) {
        self.screen.console.panic_copy(&self.screen.host);
    }

    fn dumb(&self) -> Option<DumbLimits> {
        // Every format a resource can have is 32 bits a pixel.
        Some(DumbLimits {
            only_bpp: Some(32),
            ..DumbLimits::default()
        })
    }
}

fn card(
    screen: &Arc<Screen>,
    cursor: Option<Arc<cursor::Cursor>>,
    three: Option<Arc<render3d::ThreeD>>,
) -> Option<GpuCard> {
    let mut b = KmsBuilder::new(KmsLimits {
        min_width: 1,
        max_width: MAX_SIZE,
        min_height: 1,
        max_height: MAX_SIZE,
    });
    let c = b.crtc(Arc::new(Crtc));
    b.plane(
        Arc::new(Plane(Arc::clone(screen))),
        PlaneKind::Primary,
        1 << c,
    );
    if let Some(cursor) = cursor {
        b.plane(
            Arc::new(cursor::CursorPlane(cursor)),
            PlaneKind::Cursor,
            1 << c,
        );
    }
    let e = b.encoder(Arc::new(Encoder), 1 << c, 0);
    b.connector(Arc::new(Connector(Arc::clone(screen))), &[e]);
    Some(GpuCard {
        kms: b.build().ok()?,
        screen: Arc::clone(screen),
        three,
    })
}

/// A `vtgpuN` instance.
pub struct VtGpu {
    dev: Arc<VirtioDevice>,
    unit: u32,
    host: Arc<Control>,
    /// The cursor queue, if the device has one.
    cursor: Option<Arc<Control>>,
    edid: bool,
    /// What was negotiated.
    features: u64,
    card: SpinLock<Option<Arc<Card>>>,
    screen: SpinLock<Option<Arc<Screen>>>,
    /// The interrupt for configuration changes (with its index), until
    /// started.
    lines: SpinLock<Vec<(IrqLine, usize)>>,
    /// The device said its configuration changed.
    changed: AtomicBool,
    /// The device put answers on the control queue.
    answers: AtomicBool,
    /// The 3D side, if the host has it.
    three: SpinLock<Option<Arc<render3d::ThreeD>>>,
}

impl core::fmt::Debug for VtGpu {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "VtGpu(vtgpu{})", self.unit)
    }
}

/// The device's interrupt: the control queue has answers, or the
/// configuration changed.
fn filter(d: &VtGpu, irq: usize, _: &IrqCx) -> Filter {
    // On a shared line the status byte says whether it was this device
    // (reading it clears it); a vector of its own is the device's, for
    // what it was given to.
    let isr = if d.dev.shared_line() {
        d.dev.isr()
    } else {
        let queue = d.dev.queue_irq(0) == Some(irq);
        let config = d.dev.config_irq() == Some(irq);
        u8::from(queue) | u8::from(config) << 1
    };
    if isr & 3 == 0 {
        return Filter::Stray;
    }
    if isr & 1 != 0 {
        d.answers.store(true, Ordering::Release);
    }
    if isr & 2 != 0 {
        d.changed.store(true, Ordering::Release);
    }
    Filter::Schedule
}

fn handler(d: &VtGpu, _: usize, s: &Sleepable) {
    if d.answers.swap(false, Ordering::AcqRel) {
        d.host.poll();
    }
    if d.changed.swap(false, Ordering::AcqRel) {
        d.display_changed(s);
    }
}

impl VtGpu {
    fn display_changed(&self, s: &Sleepable) {
        let events = self.dev.config32(CFG_EVENTS_READ);
        if events & EVENT_DISPLAY == 0 {
            return;
        }
        self.dev
            .set_config32(CFG_EVENTS_CLEAR, events & EVENT_DISPLAY);
        let Some(screen) = self.screen.lock().clone() else {
            return;
        };
        let Some(info) = self.host.ask(Command::GetDisplayInfo) else {
            return;
        };
        let Some((w, h)) = proto::display_info(&info)
            .into_iter()
            .find(|&(n, _, _)| n == screen.number)
            .map(|(_, w, h)| (w, h))
            .filter(|&(w, h)| (1..=MAX_SIZE).contains(&w) && (1..=MAX_SIZE).contains(&h))
        else {
            return;
        };
        if screen.width.load(Ordering::Acquire) == w && screen.height.load(Ordering::Acquire) == h {
            return;
        }
        screen.width.store(w, Ordering::Release);
        screen.height.store(h, Ordering::Release);
        if self.edid
            && let Some(a) = self.host.ask(Command::GetEdid {
                scanout: screen.number,
            })
        {
            *screen.edid.lock() = proto::edid(&a).map(<[u8]>::to_vec);
        }
        bus::manager().log(format_args!(
            "vtgpu{}: the display is now {w}x{h}",
            self.unit
        ));
        // The console, if it is what the display shows, takes the new size.
        if screen.console.is_visible()
            && let old = screen.console.get()
            && let Some(console) =
                console::Console::new(&self.host, screen.number, w, h, old.as_deref())
        {
            let (phys, cw, ch) = console.frame();
            let _ = bus::manager().console_retarget(s, phys, cw, ch, cw);
            screen.console.set(console);
        }
        // What drm-kmod sends (`drm_sysfs_connector_hotplug_event`).
        let card = self.card.lock().clone();
        if let Some(card) = card {
            let id = card
                .driver()
                .kms()
                .and_then(|k| k.connector_ids().first().copied());
            if let Some(id) = id {
                let data = alloc::format!("cdev=dri/card{} connector={id}", card.unit());
                bus::manager().notify("DRM", "CONNECTOR", "HOTPLUG", Some(&data));
            }
        }
    }
}

/// Where the device's configuration has its events: those to read, and
/// those to clear (virtio 1.2 §5.7.4).
const CFG_EVENTS_READ: u16 = 0;
const CFG_EVENTS_CLEAR: u16 = 4;
/// `VIRTIO_GPU_EVENT_DISPLAY`: the display information changed.
const EVENT_DISPLAY: u32 = 1;

impl Driver for VtGpu {
    const NAME: &'static str = "vtgpu";
    const IDS: Ids = Ids::Virtio(&[VirtioId::new(device_type::GPU)]);

    fn describe(_: &Ident) -> String {
        "VirtIO GPU".into()
    }

    fn attach(cx: &mut AttachCx<'_>) -> Result<Self, AttachError> {
        let dev = cx
            .bus_data_arc::<VirtioDevice>()
            .ok_or(AttachError::Decline)?;
        let features = dev
            .negotiate(
                proto::F_EDID | proto::F_VIRGL | proto::F_RESOURCE_BLOB | proto::F_CONTEXT_INIT,
            )
            .map_err(|_| AttachError::Device("feature negotiation failed"))?;
        // Once a queue is set up the device may DMA: any failure from here
        // resets it before the memory goes.
        let built = (|| -> Result<_, AttachError> {
            let tag = dev.dma_tag(cx, DmaConstraints::UNLIMITED)?;
            // The device is given buffers' pages by their addresses: bus
            // addresses, which behind an IOMMU are mapped for it.
            if tag.domain().is_some() {
                bus::manager().log(format_args!(
                    "vtgpu{}: behind an IOMMU, buffers are mapped for the device",
                    cx.unit()
                ));
            }
            let vq = dev
                .queue(&tag, 0, QUEUE)
                .map_err(|_| AttachError::Device("control queue"))?;
            let control = Control::new(tag.clone(), vq).ok_or(AttachError::NoMemory)?;
            // The cursor queue is the second; a device without it has no
            // hardware cursor.
            let cursor = dev
                .queue(&tag, 1, CURSOR_QUEUE)
                .ok()
                .and_then(|vq| Control::new(tag, vq))
                .map(Arc::new);
            Ok((control, cursor))
        })();
        let (host, cursor) = built.inspect_err(|_| dev.reset())?;
        // Without an interrupt for it, the display keeps the size it had,
        // and the control queue's answers are collected when it is next used.
        let mut lines = Vec::new();
        for irq in [dev.config_irq(), dev.queue_irq(0)].into_iter().flatten() {
            if !lines.iter().any(|&(_, i)| i == irq)
                && let Ok(line) = cx.irq(irq)
            {
                lines.push((line, irq));
            }
        }
        Ok(Self {
            dev,
            unit: cx.unit(),
            host: Arc::new(host),
            cursor,
            edid: features & proto::F_EDID != 0,
            features,
            card: SpinLock::new(None),
            screen: SpinLock::new(None),
            lines: SpinLock::new(lines),
            changed: AtomicBool::new(false),
            answers: AtomicBool::new(false),
            three: SpinLock::new(None),
        })
    }

    fn start(&self, cx: &mut StartCx<'_, Self>) -> Result<(), AttachError> {
        self.dev.ready();
        let info = self
            .host
            .ask(Command::GetDisplayInfo)
            .ok_or(AttachError::Device("no display information"))?;
        let (number, width, height) = proto::display_info(&info)
            .first()
            .copied()
            .filter(|&(_, w, h)| (1..=MAX_SIZE).contains(&w) && (1..=MAX_SIZE).contains(&h))
            .unwrap_or((0, 1024, 768));
        let edid = if self.edid {
            self.host
                .ask(Command::GetEdid { scanout: number })
                .and_then(|a| proto::edid(&a).map(<[u8]>::to_vec))
        } else {
            None
        };
        let screen = Arc::new(Screen {
            host: Arc::clone(&self.host),
            number,
            width: AtomicU32::new(width),
            height: AtomicU32::new(height),
            edid: SpinLock::new(edid),
            scanout: SpinLock::new(Some(Box::new(Scanout::new(number)))),
            console: console::State::new(),
        });
        let cursor = self
            .cursor
            .clone()
            .map(|queue| Arc::new(cursor::Cursor::new(number, Arc::clone(&self.host), queue)));
        let three = render3d::ThreeD::probe(&self.host, &self.dev, self.unit, self.features);
        *self.three.lock() = three.clone();
        let driver = card(&screen, cursor, three).ok_or(AttachError::Device("no card"))?;
        let card = drm::register(Arc::new(driver))
            .map_err(|_| AttachError::Device("registering the card"))?;
        bus::manager().log(format_args!(
            "vtgpu{}: card{}, scanout {number} at {width}x{height}",
            self.unit,
            card.unit()
        ));
        dri::publish(
            cx.sleepable(),
            card.unit(),
            self.three.lock().is_some(),
            self.dev.bus_id(),
        );
        // The console moves to this display, in place of the firmware's.
        match console::Console::new(&self.host, number, width, height, None) {
            None => bus::manager().log(format_args!(
                "vtgpu{}: no framebuffer for the console",
                self.unit
            )),
            Some(console) => {
                // The firmware's card is this screen's only when this is the
                // VGA-class device (`virtio-vga`): another display on the side
                // is another screen, and its card still works.
                let gone = if self.dev.pci_class() >> 8 == 0x0300 {
                    drm::retire_firmware_cards(cx.sleepable())
                } else {
                    0
                };
                let (phys, w, h) = console.frame();
                let moved = bus::manager().console_retarget(cx.sleepable(), phys, w, h, w);
                bus::manager().log(format_args!(
                    "vtgpu{}: the console {} on this display{}",
                    self.unit,
                    if moved { "is" } else { "did not move to" },
                    if moved && gone > 0 {
                        ", in place of the firmware's"
                    } else {
                        ""
                    }
                ));
                screen.console.set(console);
                screen.console.run(Arc::clone(&self.host));
            }
        }
        *self.screen.lock() = Some(screen);
        *self.card.lock() = Some(card);
        // Changes of the display's size, and the control queue's answers,
        // arrive as interrupts.
        let lines = core::mem::take(&mut *self.lines.lock());
        let any = !lines.is_empty();
        for (line, irq) in lines {
            cx.interrupt(line, Some(filter), Some(handler), irq)?;
        }
        if any {
            self.host.enable_interrupts();
        }
        Ok(())
    }

    fn stop(&self, cx: &mut StopCx<'_>, _: StopReason) {
        if let Some(s) = self.screen.lock().take() {
            s.console.stop();
        }
        let card = self.card.lock().take();
        if let Some(card) = card {
            card.unregister(cx.sleepable());
        }
        // The device lets go of every buffer.
        self.dev.reset();
    }
}

/// The driver, for the device table.
pub const DRIVER: DriverDecl = DriverDecl::of::<VtGpu>();

#[cfg(test)]
mod tests;
