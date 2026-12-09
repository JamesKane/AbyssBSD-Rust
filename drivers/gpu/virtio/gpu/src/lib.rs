// SPDX-License-Identifier: BSD-2-Clause
//! The virtio GPU (`vtgpu`), two dimensional: kernel mode setting over a
//! device that shows copies of the guest's buffers.
//!
//! It is the display of a virtual machine given `virtio-gpu`, as a
//! `/dev/dri/card<N>` named `virtio_gpu`, which is the name Mesa picks its
//! driver by. One scanout: the first the device has enabled. The cursor
//! queue, the 3D commands, resizes and the console on this display are not
//! here yet.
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

use abi::drm::{
    DRM_MODE_CONNECTOR_VIRTUAL, DRM_MODE_ENCODER_VIRTUAL, DRM_MODE_TYPE_DRIVER,
    DRM_MODE_TYPE_PREFERRED,
};
use abi::errno::Errno;
use bus::{AttachCx, AttachError, Driver, DriverDecl, Ident, Ids, StartCx, StopCx, StopReason};
use devtree::ids::VirtioId;
use drm::kms::{
    Connection, ConnectorHw, CrtcHw, EncoderHw, Fb, Kms, KmsLimits, PlaneHw, PlaneKind, PlaneUpdate,
};
use drm::{Card, DriverInfo, DrmDriver, DumbLimits, KmsBuilder};
use drm_fourcc::{Fourcc, format};
use kms_check::Mode;
use sync::SpinLock;
use virtio::{VirtioDevice, device_type};
use vm::dma::DmaConstraints;

mod display;
mod dri;
pub mod proto;
mod queue;

use display::{Layout, Memory, Scanout};
use proto::{Command, Rect};
use queue::Control;

/// Entries wanted in the control queue.
const QUEUE: u16 = 64;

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
    width: u32,
    height: u32,
    edid: Option<Vec<u8>>,
    /// The scanout's resources, taken out while a commit uses them: the
    /// core lets one commit at a time reach a card, and sending may
    /// allocate, which no spin lock's holder does.
    scanout: SpinLock<Option<Box<Scanout<Fb>>>>,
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
                    scanout.show(&*self.0.host, fb, layout, rect, || {
                        Some(Memory {
                            pages: gem.phys_pages().ok()?,
                            keep: Arc::clone(gem) as _,
                        })
                    });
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
        alloc::vec![mode_of(self.0.width, self.0.height)]
    }

    fn edid(&self) -> Option<Vec<u8>> {
        self.0.edid.clone()
    }
}

/// The card.
struct GpuCard {
    kms: Kms,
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

    fn dumb(&self) -> Option<DumbLimits> {
        // Every format a resource can have is 32 bits a pixel.
        Some(DumbLimits {
            only_bpp: Some(32),
            ..DumbLimits::default()
        })
    }
}

fn card(screen: &Arc<Screen>) -> Option<GpuCard> {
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
    let e = b.encoder(Arc::new(Encoder), 1 << c, 0);
    b.connector(Arc::new(Connector(Arc::clone(screen))), &[e]);
    Some(GpuCard {
        kms: b.build().ok()?,
    })
}

/// A `vtgpuN` instance.
pub struct VtGpu {
    dev: Arc<VirtioDevice>,
    unit: u32,
    host: Arc<Control>,
    edid: bool,
    card: SpinLock<Option<Arc<Card>>>,
}

impl core::fmt::Debug for VtGpu {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "VtGpu(vtgpu{})", self.unit)
    }
}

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
            .negotiate(proto::F_EDID)
            .map_err(|_| AttachError::Device("feature negotiation failed"))?;
        // Once a queue is set up the device may DMA: any failure from here
        // resets it before the memory goes.
        let built = (|| {
            let tag = dev.dma_tag(cx, DmaConstraints::UNLIMITED)?;
            // The device is given buffers' pages by their addresses.
            if tag.domain().is_some() {
                return Err(AttachError::Device("behind an IOMMU, not supported yet"));
            }
            let vq = dev
                .queue(&tag, 0, QUEUE)
                .map_err(|_| AttachError::Device("control queue"))?;
            Control::new(tag, vq).ok_or(AttachError::NoMemory)
        })();
        let host = built.inspect_err(|_| dev.reset())?;
        Ok(Self {
            dev,
            unit: cx.unit(),
            host: Arc::new(host),
            edid: features & proto::F_EDID != 0,
            card: SpinLock::new(None),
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
            width,
            height,
            edid,
            scanout: SpinLock::new(Some(Box::new(Scanout::new(number)))),
        });
        let driver = card(&screen).ok_or(AttachError::Device("no card"))?;
        let card = drm::register(Arc::new(driver))
            .map_err(|_| AttachError::Device("registering the card"))?;
        bus::manager().log(format_args!(
            "vtgpu{}: card{}, scanout {number} at {width}x{height}",
            self.unit,
            card.unit()
        ));
        dri::publish(cx.sleepable(), card.unit(), self.dev.bus_id());
        *self.card.lock() = Some(card);
        Ok(())
    }

    fn stop(&self, cx: &mut StopCx<'_>, _: StopReason) {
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
