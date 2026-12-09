// SPDX-License-Identifier: BSD-2-Clause
//! The older cursor calls (`MODE_CURSOR`, `MODE_CURSOR2`): an image from a
//! buffer, a position, and a hot spot, on the display controller's cursor
//! plane. Each call is one plane commit; the framebuffer over the buffer is
//! the core's own, and goes when the next image replaces it.
//!
//! Behavior reference: the calls as a program sees them
//! (`drm_mode_cursor_universal`); docs/GRAPHICS.md §5.

use abi::drm::*;
use abi::errno::Errno;
use drm_fourcc::{MOD_LINEAR, format};
use kms_check::{DstRect, ObjId, SrcRect};
use sched::Sleepable;

use crate::card::Open;
use crate::commit::Flags;
use crate::kms::{Fb, PlaneKind, PlaneSt};

/// Marks a framebuffer the core made for a cursor image.
const CURSOR_FB: u32 = 1 << 31;
/// The cursor images the core takes: `DRM_CAP_CURSOR_WIDTH` by `..._HEIGHT`.
const SIZE: u32 = 64;

pub(crate) fn mode_cursor(f: &Open, s: &Sleepable, a: &mut DrmModeCursor) -> Result<usize, Errno> {
    cursor(f, s, a, 0, 0)
}

pub(crate) fn mode_cursor2(
    f: &Open,
    s: &Sleepable,
    a: &mut DrmModeCursor2,
) -> Result<usize, Errno> {
    let one = DrmModeCursor {
        flags: a.flags,
        crtc_id: a.crtc_id,
        x: a.x,
        y: a.y,
        width: a.width,
        height: a.height,
        handle: a.handle,
    };
    cursor(f, s, &one, a.hot_x, a.hot_y)
}

fn cursor(
    f: &Open,
    s: &Sleepable,
    a: &DrmModeCursor,
    hot_x: i32,
    hot_y: i32,
) -> Result<usize, Errno> {
    let k = crate::atomic::master_kms(f)?;
    if a.flags == 0 || a.flags & !DRM_MODE_CURSOR_FLAGS != 0 {
        return Err(Errno::EINVAL);
    }
    let ci = k.crtc_index(ObjId(a.crtc_id)).ok_or(Errno::ENOENT)?;
    let pi = k
        .planes
        .iter()
        .position(|p| p.kind == PlaneKind::Cursor && p.possible_crtcs & (1 << ci) != 0)
        .ok_or(Errno::ENXIO)?;
    let mut new = k.state();
    let old = new.planes[pi].clone();
    let mut made = None;
    if a.flags & DRM_MODE_CURSOR_BO != 0 {
        if a.handle == 0 {
            new.planes[pi] = PlaneSt {
                extra: old.extra.clone(),
                ..PlaneSt::default()
            };
        } else {
            if a.width == 0 || a.height == 0 || a.width > SIZE || a.height > SIZE {
                return Err(Errno::EINVAL);
            }
            let gem = f.gem(a.handle).ok_or(Errno::ENOENT)?;
            let pitch = a.width * 4;
            if u64::from(pitch) * u64::from(a.height) > gem.size() {
                return Err(Errno::EINVAL);
            }
            let id = k.add_fb(Fb {
                id: ObjId(0),
                width: a.width,
                height: a.height,
                format: format::ARGB8888,
                modifier: MOD_LINEAR,
                flags: CURSOR_FB,
                gems: [Some(gem), None, None, None],
                pitches: [pitch, 0, 0, 0],
                offsets: [0; 4],
                owner: f.id,
            })?;
            made = Some(id);
            new.planes[pi] = PlaneSt {
                crtc: Some(ObjId(a.crtc_id)),
                fb: Some(id),
                src: SrcRect {
                    x: 0,
                    y: 0,
                    w: a.width << 16,
                    h: a.height << 16,
                },
                dst: DstRect {
                    x: old.dst.x,
                    y: old.dst.y,
                    w: a.width,
                    h: a.height,
                },
                extra: old.extra.clone(),
            };
            // The hot spot goes with the image, where the plane has the
            // properties for it.
            let specs = k.planes[pi].hw.properties();
            for (name, v) in [("HOTSPOT_X", hot_x), ("HOTSPOT_Y", hot_y)] {
                if let Some(i) = specs.iter().position(|p| p.name == name)
                    && let Some(slot) = new.planes[pi].extra.get_mut(i)
                {
                    *slot = i64::from(v).cast_unsigned();
                }
            }
        }
    }
    if a.flags & DRM_MODE_CURSOR_MOVE != 0 && new.planes[pi].fb.is_some() {
        new.planes[pi].dst.x = a.x;
        new.planes[pi].dst.y = a.y;
    }
    if let Err(e) = k.commit(f, s, &new, Flags::default()) {
        if let Some(id) = made {
            let _ = k.remove_fb(id, f.id);
        }
        return Err(e);
    }
    // The image before this one is not needed any more.
    if let Some(id) = old.fb
        && Some(id) != new.planes[pi].fb
        && k.fb(id).is_some_and(|fb| fb.flags & CURSOR_FB != 0)
    {
        let _ = k.remove_fb(id, f.id);
    }
    Ok(0)
}
