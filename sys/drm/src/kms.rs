// SPDX-License-Identifier: BSD-2-Clause
//! The kernel mode setting object model: display controllers (CRTCs, in
//! Direct Rendering Manager's name for them), planes, encoders and connectors, with typed
//! properties, blobs and framebuffers.
//!
//! Display hardware is several drivers (GRAPHICS.md §7.2): each publishes
//! a narrow trait for its object, and the aggregate that owns the card
//! builds the graph with [`KmsBuilder`]. The core owns the state, checks
//! it (`drivers/gpu/common/kms-check`) and tells the objects to commit.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64};

use abi::drm::*;
use abi::errno::Errno;
use drm_fourcc::{Fourcc, MOD_LINEAR, Modifier};
use kms_check::{DstRect, Mode, ObjId, SrcRect};
use sched::lock::{LockClass, Mutex};
use sched::{Sleepable, WaitQueue};
use sync::SpinLock;

use crate::Ticker;
use crate::card::Open;
use crate::gem::Gem;

/// The lock one commit holds while it programs the hardware. It sleeps,
/// because the hardware may: clocks and resets are asked of firmware, and
/// their locks are above this one in the order (260 and up).
pub(crate) static COMMIT: LockClass = LockClass::new("drm commit", 240);

/// A property's number in a device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PropId(pub u32);

/// What a property holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropKind {
    /// Unsigned, `min..=max`.
    Range { min: u64, max: u64 },
    /// Signed, `min..=max` (a value is its two's complement).
    SignedRange { min: i64, max: i64 },
    /// One of the named values.
    Enum(&'static [(&'static str, u64)]),
    /// Any combination of the named bits (the value is bit numbers' mask).
    Bitmask(&'static [(&'static str, u64)]),
    /// The ID of a blob.
    Blob,
    /// The ID of an object of this type (`DRM_MODE_OBJECT_*`).
    Object(u32),
}

/// A property a driver adds to its object, beyond the standard ones.
#[derive(Clone, Copy, Debug)]
pub struct PropSpec {
    pub name: &'static str,
    pub kind: PropKind,
    pub default: u64,
    /// Settable only by the driver.
    pub immutable: bool,
}

/// A property as the device registers it.
#[derive(Clone, Debug)]
pub struct Prop {
    pub id: PropId,
    pub name: &'static str,
    pub kind: PropKind,
    pub immutable: bool,
    /// Only the atomic ioctl sets it (`DRM_MODE_PROP_ATOMIC`).
    pub atomic: bool,
}

impl Prop {
    /// The `flags` field `GETPROPERTY` reports.
    #[must_use]
    pub fn flags(&self) -> u32 {
        let mut f = match self.kind {
            PropKind::Range { .. } => DRM_MODE_PROP_RANGE,
            PropKind::SignedRange { .. } => DRM_MODE_PROP_SIGNED_RANGE,
            PropKind::Enum(_) => DRM_MODE_PROP_ENUM,
            PropKind::Bitmask(_) => DRM_MODE_PROP_BITMASK,
            PropKind::Blob => DRM_MODE_PROP_BLOB,
            PropKind::Object(_) => DRM_MODE_PROP_OBJECT,
        };
        if self.immutable {
            f |= DRM_MODE_PROP_IMMUTABLE;
        }
        if self.atomic {
            f |= DRM_MODE_PROP_ATOMIC;
        }
        f
    }
}

/// `DRM_PLANE_TYPE_*`: the `type` property's values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PlaneKind {
    Overlay = 0,
    Primary = 1,
    Cursor = 2,
}

/// How a connector stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    Connected,
    Disconnected,
    Unknown,
}

impl Connection {
    pub(crate) fn wire_value(self) -> u32 {
        match self {
            Self::Connected => DRM_MODE_CONNECTED,
            Self::Disconnected => DRM_MODE_DISCONNECTED,
            Self::Unknown => DRM_MODE_UNKNOWNCONNECTION,
        }
    }
}

/// What a display controller is being asked to do in a commit.
#[derive(Debug)]
pub struct CrtcUpdate<'a> {
    /// Its place in the device's list of display controllers.
    pub index: usize,
    pub old: &'a CrtcSt,
    pub new: &'a CrtcSt,
    /// Whether the controller turns on or off, or changes mode.
    pub modeset: bool,
    /// The requesting thread, for a commit (`None` while checking): a
    /// controller that sets clocks may sleep on it.
    pub s: Option<&'a Sleepable>,
}

/// What a plane is being asked to do in a commit.
#[derive(Debug)]
pub struct PlaneUpdate<'a> {
    /// Its place in the device's list of planes.
    pub index: usize,
    /// The display controller it scans out on, if any.
    pub crtc: Option<usize>,
    pub fb: Option<&'a Arc<Fb>>,
    /// The part of it that shows, clipped to the mode.
    pub visible: kms_check::Visible,
    pub old: &'a PlaneSt,
    pub new: &'a PlaneSt,
}

/// A display controller's hardware: one display pipeline (scanout engine
/// and timing generator; the Direct Rendering Manager calls it a CRTC).
pub trait CrtcHw: Send + Sync {
    /// Properties it adds to the standard ones.
    fn properties(&self) -> &[PropSpec] {
        &[]
    }
    /// The size of the gamma lookup table, 0 for none.
    fn gamma_size(&self) -> u32 {
        0
    }
    /// Turns the vertical blanking interrupt on while something waits
    /// for a frame, and off when nothing does (a controller with the
    /// interrupt off saves its wakeups).
    fn vblank_enable(&self, on: bool) {
        let _ = on;
    }
    /// Whether the hardware raises a vertical blanking interrupt, whose
    /// thread handler calls [`Kms::vblank`]. Without one the core times
    /// frames itself, from the mode's refresh rate.
    fn vblank_interrupt(&self) -> bool {
        false
    }
    /// Refuses a state the hardware cannot do, beyond the generic rules.
    ///
    /// # Errors
    ///
    /// `EINVAL` (or another error number) for a state it cannot show.
    fn check(&self, update: &CrtcUpdate<'_>) -> Result<(), Errno> {
        let _ = update;
        Ok(())
    }
    /// Programs the controller; called after its planes' commits, so it
    /// is the place to latch the new state (a shadow register flush).
    fn commit(&self, update: &CrtcUpdate<'_>) {
        let _ = update;
    }
}

/// A plane's hardware: one layer.
pub trait PlaneHw: Send + Sync {
    /// Pixel formats it scans out.
    fn formats(&self) -> &[Fourcc];
    /// Modifiers it accepts, for every format.
    fn modifiers(&self) -> &[Modifier] {
        &[MOD_LINEAR]
    }
    /// Scale limits (source over destination, 16.16), `None` for 1:1.
    fn scale(&self) -> Option<(u32, u32)> {
        None
    }
    /// Properties it adds to the standard ones.
    fn properties(&self) -> &[PropSpec] {
        &[]
    }
    /// Refuses a state the hardware cannot do, beyond the generic rules.
    ///
    /// # Errors
    ///
    /// `EINVAL` (or another error number) for a state it cannot show.
    fn check(&self, update: &PlaneUpdate<'_>) -> Result<(), Errno> {
        let _ = update;
        Ok(())
    }
    /// Programs the layer.
    fn commit(&self, update: &PlaneUpdate<'_>) {
        let _ = update;
    }
}

/// An encoder's hardware: a transmitter between a display controller and
/// a connector.
pub trait EncoderHw: Send + Sync {
    /// `DRM_MODE_ENCODER_*`.
    fn kind(&self) -> u32;
    /// Starts sending display controller `crtc`'s output in `mode`. Called
    /// on the committing thread, which may sleep on `s`.
    fn enable(&self, s: &Sleepable, crtc: usize, mode: &Mode) {
        let _ = (s, crtc, mode);
    }
    /// Stops sending. As [`EncoderHw::enable`], it may sleep on `s`.
    fn disable(&self, s: &Sleepable) {
        let _ = s;
    }
}

/// A connector's hardware: a port, and what is plugged into it.
pub trait ConnectorHw: Send + Sync {
    /// `DRM_MODE_CONNECTOR_*`.
    fn kind(&self) -> u32;
    /// Whether a display is there (probes the hardware).
    fn detect(&self) -> Connection;
    /// The modes the display accepts, the preferred first.
    fn modes(&self) -> Vec<Mode>;
    /// Its display identification data (EDID), if it has any.
    fn edid(&self) -> Option<Vec<u8>> {
        None
    }
    /// The display's size in millimetres, 0 if unknown.
    fn size_mm(&self) -> (u32, u32) {
        (0, 0)
    }
    /// Properties it adds to the standard ones.
    fn properties(&self) -> &[PropSpec] {
        &[]
    }
}

/// The device's size limits for framebuffers.
#[derive(Clone, Copy, Debug)]
pub struct KmsLimits {
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
}

/// What a plane's state is (committed, or pending in a commit).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaneSt {
    pub crtc: Option<ObjId>,
    pub fb: Option<ObjId>,
    pub src: SrcRect,
    pub dst: DstRect,
    /// Values of the driver's own properties, in [`PropSpec`] order.
    pub extra: Vec<u64>,
}

/// A display controller's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CrtcSt {
    pub active: bool,
    pub mode: Option<Mode>,
    /// The blob the mode came from, 0 for none.
    pub mode_blob: Option<ObjId>,
    pub extra: Vec<u64>,
}

/// A connector's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnSt {
    pub crtc: Option<ObjId>,
    pub dpms: u64,
    pub extra: Vec<u64>,
}

/// A device's whole display state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub crtcs: Vec<CrtcSt>,
    pub planes: Vec<PlaneSt>,
    pub conns: Vec<ConnSt>,
}

pub(crate) struct CrtcObj {
    pub id: ObjId,
    pub hw: Arc<dyn CrtcHw>,
    /// Standard properties, then the driver's.
    pub props: Vec<PropId>,
}

pub(crate) struct PlaneObj {
    pub id: ObjId,
    pub hw: Arc<dyn PlaneHw>,
    pub kind: PlaneKind,
    pub possible_crtcs: u32,
    pub props: Vec<PropId>,
}

pub(crate) struct EncoderObj {
    pub id: ObjId,
    pub hw: Arc<dyn EncoderHw>,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

pub(crate) struct ConnectorObj {
    pub id: ObjId,
    pub hw: Arc<dyn ConnectorHw>,
    /// Encoder indices it can use.
    pub encoders: Vec<usize>,
    pub props: Vec<PropId>,
}

/// A framebuffer: planes of buffers, in a format.
#[derive(Debug)]
pub struct Fb {
    pub id: ObjId,
    pub width: u32,
    pub height: u32,
    pub format: Fourcc,
    pub modifier: Modifier,
    pub flags: u32,
    pub gems: [Option<Arc<Gem>>; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
    /// The file that made it (it goes when the file closes).
    pub owner: u64,
}

/// A property blob.
#[derive(Debug)]
pub struct Blob {
    pub id: ObjId,
    pub data: Vec<u8>,
    /// The file that made it, 0 for the device's own.
    pub owner: u64,
}

/// The standard property names and their places in an object's list.
pub(crate) struct Std {
    pub plane_type: PropId,
    pub fb_id: PropId,
    pub plane_crtc_id: PropId,
    pub src: [PropId; 4],
    pub dst: [PropId; 4],
    pub in_formats: PropId,
    /// A sync file the commit waits for before the plane's new buffer is
    /// shown; never held in the state (it reads back as -1).
    pub in_fence_fd: PropId,
    pub active: PropId,
    pub mode_id: PropId,
    pub dpms: PropId,
    pub edid: PropId,
    pub conn_crtc_id: PropId,
}

/// A commit's completion, waiting for its frame: the event it owes the
/// file that asked, built in advance so that sending allocates nothing.
pub(crate) struct Pending {
    pub id: u64,
    pub event: Option<(Weak<Open>, Vec<u8>)>,
}

/// What waits for a frame count (`WAIT_VBLANK`, `CRTC_QUEUE_SEQUENCE`):
/// an event built in advance, or nothing for a thread that sleeps.
pub(crate) struct Waiter {
    pub target: u64,
    pub event: Option<(Weak<Open>, Vec<u8>)>,
}

/// A display controller's running state: the frame count and what waits
/// for the next frame.
#[derive(Default)]
pub(crate) struct CrtcRt {
    /// When the last frame began, in nanoseconds of uptime.
    pub last_ns: u64,
    /// Waits for a frame count.
    pub waiters: Vec<Waiter>,
    /// Whether the frame timer is running.
    pub armed: bool,
    pub seq: u64,
    pub pending: Vec<Pending>,
    pub ticker: Option<Box<dyn Ticker>>,
}

/// The display side of a card.
pub struct Kms {
    pub(crate) limits: KmsLimits,
    pub(crate) crtcs: Vec<CrtcObj>,
    pub(crate) planes: Vec<PlaneObj>,
    pub(crate) encoders: Vec<EncoderObj>,
    pub(crate) connectors: Vec<ConnectorObj>,
    pub(crate) props: Vec<Prop>,
    pub(crate) std: Std,
    pub(crate) state: SpinLock<State>,
    pub(crate) blobs: SpinLock<BTreeMap<ObjId, Arc<Blob>>>,
    pub(crate) fbs: SpinLock<BTreeMap<ObjId, Arc<Fb>>>,
    /// Each plane's `IN_FORMATS` blob.
    pub(crate) in_formats: Vec<ObjId>,
    /// Per display controller: frames and pending completions.
    pub(crate) rt: Vec<SpinLock<CrtcRt>>,
    /// Woken when a completion is sent.
    pub(crate) done: WaitQueue,
    /// One commit programs the hardware at a time. A sleepable lock:
    /// what it is held over may sleep.
    pub(crate) commit_lock: Mutex<()>,
    pub(crate) commit_id: AtomicU64,
    /// The framebuffer each plane shows, kept while the device has
    /// forgotten it (removed, but still on screen).
    pub(crate) shown: SpinLock<Vec<Option<Arc<Fb>>>>,
    /// The card's unit, for the timer's callback to find it again.
    pub(crate) unit: AtomicU32,
    pub(crate) next_id: SpinLock<u32>,
}

impl core::fmt::Debug for Kms {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "Kms({} crtcs, {} planes, {} connectors)",
            self.crtcs.len(),
            self.planes.len(),
            self.connectors.len()
        )
    }
}

/// The most blobs and framebuffers the device holds, a guard against a
/// client that never frees.
const MAX_OBJECTS: usize = 4096;
/// The biggest blob (a mode list or a display's identification data is far smaller).
pub const MAX_BLOB: usize = 1 << 20;

impl Kms {
    fn alloc_id(&self) -> ObjId {
        let mut n = self.next_id.lock();
        let id = *n;
        *n += 1;
        ObjId(id)
    }

    pub(crate) fn prop(&self, id: PropId) -> Option<&Prop> {
        self.props.get(usize::try_from(id.0).ok()?.checked_sub(1)?)
    }

    pub(crate) fn crtc_index(&self, id: ObjId) -> Option<usize> {
        self.crtcs.iter().position(|c| c.id == id)
    }

    pub(crate) fn plane_index(&self, id: ObjId) -> Option<usize> {
        self.planes.iter().position(|p| p.id == id)
    }

    pub(crate) fn connector_index(&self, id: ObjId) -> Option<usize> {
        self.connectors.iter().position(|c| c.id == id)
    }

    /// The properties of object `id`, of type `kind` or any: `ENOENT` for
    /// no such object, `None` for one that has no properties.
    pub(crate) fn object_props(&self, id: ObjId, kind: u32) -> Result<Option<&[PropId]>, Errno> {
        let is = |t: u32| kind == DRM_MODE_OBJECT_ANY || kind == t;
        if let Some(i) = self.crtc_index(id).filter(|_| is(DRM_MODE_OBJECT_CRTC)) {
            Ok(Some(&self.crtcs[i].props))
        } else if let Some(i) = self.plane_index(id).filter(|_| is(DRM_MODE_OBJECT_PLANE)) {
            Ok(Some(&self.planes[i].props))
        } else if let Some(i) = self
            .connector_index(id)
            .filter(|_| is(DRM_MODE_OBJECT_CONNECTOR))
        {
            Ok(Some(&self.connectors[i].props))
        } else if (is(DRM_MODE_OBJECT_ENCODER) && self.encoder_index(id).is_some())
            || (is(DRM_MODE_OBJECT_FB) && self.fb(id).is_some())
            || (is(DRM_MODE_OBJECT_BLOB) && self.blob(id).is_some())
        {
            Ok(None)
        } else {
            Err(Errno::ENOENT)
        }
    }

    pub(crate) fn encoder_index(&self, id: ObjId) -> Option<usize> {
        self.encoders.iter().position(|e| e.id == id)
    }

    /// The numbers of the display controllers, in the order they were
    /// built.
    #[must_use]
    pub fn crtc_ids(&self) -> Vec<u32> {
        self.crtcs.iter().map(|c| c.id.0).collect()
    }

    /// The numbers of the planes, in the order they were built.
    #[must_use]
    pub fn plane_ids(&self) -> Vec<u32> {
        self.planes.iter().map(|c| c.id.0).collect()
    }

    /// The numbers of the connectors, in the order they were built.
    #[must_use]
    pub fn connector_ids(&self) -> Vec<u32> {
        self.connectors.iter().map(|c| c.id.0).collect()
    }

    /// The framebuffer `id`.
    #[must_use]
    pub fn fb(&self, id: ObjId) -> Option<Arc<Fb>> {
        self.fbs.lock().get(&id).cloned()
    }

    /// The blob `id`.
    #[must_use]
    pub fn blob(&self, id: ObjId) -> Option<Arc<Blob>> {
        self.blobs.lock().get(&id).cloned()
    }

    /// A copy of the committed state.
    #[must_use]
    pub fn state(&self) -> State {
        self.state.lock().clone()
    }

    /// Makes a blob of `data`, owned by `owner`.
    ///
    /// # Errors
    ///
    /// `EINVAL` for an empty or huge blob; `ENOMEM`; `ENOSPC` when the
    /// device holds too many.
    pub fn create_blob(&self, data: &[u8], owner: u64) -> Result<ObjId, Errno> {
        if data.is_empty() || data.len() > MAX_BLOB {
            return Err(Errno::EINVAL);
        }
        let mut v = Vec::new();
        v.try_reserve_exact(data.len()).map_err(|_| Errno::ENOMEM)?;
        v.extend_from_slice(data);
        let id = self.alloc_id();
        let mut blobs = self.blobs.lock();
        if blobs.len() >= MAX_OBJECTS {
            return Err(Errno::ENOSPC);
        }
        blobs.insert(id, Arc::new(Blob { id, data: v, owner }));
        Ok(id)
    }

    /// Destroys blob `id`, which `owner` made.
    ///
    /// # Errors
    ///
    /// `ENOENT` if there is none; `EINVAL` if another file's or the
    /// device's.
    pub fn destroy_blob(&self, id: ObjId, owner: u64) -> Result<(), Errno> {
        let mut blobs = self.blobs.lock();
        match blobs.get(&id) {
            None => Err(Errno::ENOENT),
            Some(b) if b.owner != owner || owner == 0 => Err(Errno::EPERM),
            Some(_) => {
                blobs.remove(&id);
                Ok(())
            }
        }
    }

    /// Registers a framebuffer.
    ///
    /// # Errors
    ///
    /// `ENOSPC` when the device holds too many.
    pub fn add_fb(&self, mut fb: Fb) -> Result<ObjId, Errno> {
        let id = self.alloc_id();
        fb.id = id;
        let mut fbs = self.fbs.lock();
        if fbs.len() >= MAX_OBJECTS {
            return Err(Errno::ENOSPC);
        }
        fbs.insert(id, Arc::new(fb));
        Ok(id)
    }

    /// Removes framebuffer `id`, which `owner` made. A plane showing it
    /// keeps its own reference until the next commit.
    ///
    /// # Errors
    ///
    /// `ENOENT` if there is none; `EINVAL` if another file's.
    pub fn remove_fb(&self, id: ObjId, owner: u64) -> Result<(), Errno> {
        let mut fbs = self.fbs.lock();
        match fbs.get(&id) {
            None => Err(Errno::ENOENT),
            // Another file's is as good as none (`drm_mode_closefb`).
            Some(f) if f.owner != owner => Err(Errno::ENOENT),
            Some(_) => {
                fbs.remove(&id);
                Ok(())
            }
        }
    }

    /// A closing file takes its framebuffers and blobs with it.
    pub(crate) fn release_file(&self, owner: u64) {
        let gone: Vec<_> = {
            let mut fbs = self.fbs.lock();
            let ids: Vec<ObjId> = fbs
                .iter()
                .filter(|(_, f)| f.owner == owner)
                .map(|(i, _)| *i)
                .collect();
            ids.into_iter().filter_map(|i| fbs.remove(&i)).collect()
        };
        drop(gone);
        self.blobs.lock().retain(|_, b| b.owner != owner);
    }

    /// The current value of property `prop` on object `obj` (a display controller,
    /// plane or connector), for the property ioctls.
    pub(crate) fn value(&self, obj: ObjId, prop: PropId) -> Option<u64> {
        let st = self.state.lock();
        let s = &self.std;
        if let Some(i) = self.plane_index(obj) {
            let p = &st.planes[i];
            let id = |o: Option<ObjId>| u64::from(o.map_or(0, |o| o.0));
            return Some(match prop {
                x if x == s.plane_type => self.planes[i].kind as u64,
                x if x == s.fb_id => id(p.fb),
                x if x == s.plane_crtc_id => id(p.crtc),
                x if x == s.src[0] => u64::from(p.src.x),
                x if x == s.src[1] => u64::from(p.src.y),
                x if x == s.src[2] => u64::from(p.src.w),
                x if x == s.src[3] => u64::from(p.src.h),
                // Signed values travel as two's complement in 64 bits.
                x if x == s.dst[0] => i64::from(p.dst.x).cast_unsigned(),
                x if x == s.dst[1] => i64::from(p.dst.y).cast_unsigned(),
                x if x == s.dst[2] => u64::from(p.dst.w),
                x if x == s.dst[3] => u64::from(p.dst.h),
                x if x == s.in_formats => u64::from(self.in_formats[i].0),
                x if x == s.in_fence_fd => (-1i64).cast_unsigned(),
                _ => return self.extra_value(&self.planes[i].props, &p.extra, prop),
            });
        }
        if let Some(i) = self.crtc_index(obj) {
            let c = &st.crtcs[i];
            return Some(match prop {
                x if x == s.active => u64::from(c.active),
                x if x == s.mode_id => u64::from(c.mode_blob.map_or(0, |b| b.0)),
                _ => return self.extra_value(&self.crtcs[i].props, &c.extra, prop),
            });
        }
        if let Some(i) = self.connector_index(obj) {
            let c = &st.conns[i];
            return Some(match prop {
                x if x == s.conn_crtc_id => u64::from(c.crtc.map_or(0, |o| o.0)),
                x if x == s.dpms => c.dpms,
                x if x == s.edid => 0,
                _ => return self.extra_value(&self.connectors[i].props, &c.extra, prop),
            });
        }
        None
    }

    /// A driver property's value: its place in the object's own list.
    fn extra_value(&self, props: &[PropId], extra: &[u64], prop: PropId) -> Option<u64> {
        let pos = props.iter().position(|p| *p == prop)?;
        // The standard ones come first; the driver's follow.
        let std_count = props.len() - extra.len();
        extra.get(pos.checked_sub(std_count)?).copied()
    }
}
