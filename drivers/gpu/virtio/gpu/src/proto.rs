// SPDX-License-Identifier: BSD-2-Clause
//! The control queue's commands and answers (virtio 1.2 §5.7.6), the two
//! dimensional set. All fields are little-endian.
//!
//! Behavior references: virtio 1.2 §5.7; sys/dev/virtio/gpu/virtio_gpu.h.

use alloc::vec::Vec;

use drm_fourcc::{Fourcc, format};

pub const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
pub const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
pub const CMD_RESOURCE_UNREF: u32 = 0x0102;
pub const CMD_SET_SCANOUT: u32 = 0x0103;
pub const CMD_RESOURCE_FLUSH: u32 = 0x0104;
pub const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
pub const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
pub const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
pub const CMD_GET_CAPSET_INFO: u32 = 0x0108;
pub const CMD_GET_CAPSET: u32 = 0x0109;
pub const CMD_GET_EDID: u32 = 0x010a;
pub const CMD_CTX_CREATE: u32 = 0x0200;
pub const CMD_CTX_DESTROY: u32 = 0x0201;
pub const CMD_CTX_ATTACH_RESOURCE: u32 = 0x0202;
pub const CMD_CTX_DETACH_RESOURCE: u32 = 0x0203;
pub const CMD_RESOURCE_CREATE_3D: u32 = 0x0204;
pub const CMD_TRANSFER_TO_HOST_3D: u32 = 0x0205;
pub const CMD_TRANSFER_FROM_HOST_3D: u32 = 0x0206;
pub const CMD_RESOURCE_CREATE_BLOB: u32 = 0x010c;
pub const CMD_SUBMIT_3D: u32 = 0x0207;
pub const CMD_RESOURCE_MAP_BLOB: u32 = 0x0208;
pub const CMD_RESOURCE_UNMAP_BLOB: u32 = 0x0209;
/// The cursor queue's commands.
pub const CMD_UPDATE_CURSOR: u32 = 0x0300;
pub const CMD_MOVE_CURSOR: u32 = 0x0301;

pub const RESP_OK_NODATA: u32 = 0x1100;
pub const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const RESP_OK_CAPSET: u32 = 0x1103;
pub const RESP_OK_EDID: u32 = 0x1104;
pub const RESP_OK_MAP_INFO: u32 = 0x1106;

/// Header flags: the command's answer comes when its work is done; the
/// header's ring number is meant.
pub const FLAG_FENCE: u32 = 1;
pub const FLAG_INFO_RING_IDX: u32 = 2;

/// Where blob memory comes from, and what it is for.
pub const BLOB_MEM_GUEST: u32 = 1;
pub const BLOB_MEM_HOST3D: u32 = 2;
pub const BLOB_MEM_HOST3D_GUEST: u32 = 3;
pub const BLOB_FLAG_MAPPABLE: u32 = 1;
pub const BLOB_FLAG_SHAREABLE: u32 = 2;
pub const BLOB_FLAG_CROSS_DEVICE: u32 = 4;

/// The shared memory region the GPU maps host buffers into.
pub const SHM_ID_HOST_VISIBLE: u8 = 1;

/// How the processor caches a mapped blob (`map_info`'s low bits).
pub const MAP_CACHE_MASK: u32 = 0xf;
pub const MAP_CACHE_NONE: u32 = 0;
pub const MAP_CACHE_CACHED: u32 = 1;
pub const MAP_CACHE_UNCACHED: u32 = 2;
pub const MAP_CACHE_WC: u32 = 3;

/// `VIRTIO_GPU_F_VIRGL`: the device does 3D commands.
pub const F_VIRGL: u64 = 1 << 0;
/// `VIRTIO_GPU_F_EDID`: the device answers `GET_EDID`.
pub const F_EDID: u64 = 1 << 1;
/// `VIRTIO_GPU_F_RESOURCE_BLOB`: resources of host or guest memory with no
/// format.
pub const F_RESOURCE_BLOB: u64 = 1 << 3;
/// `VIRTIO_GPU_F_CONTEXT_INIT`: a context is made for a capability set.
pub const F_CONTEXT_INIT: u64 = 1 << 4;

/// Capability sets (the host's renderers) by number.
pub const CAPSET_VIRGL: u32 = 1;
pub const CAPSET_VIRGL2: u32 = 2;
pub const CAPSET_GFXSTREAM_VULKAN: u32 = 3;
pub const CAPSET_VENUS: u32 = 4;
pub const CAPSET_CROSS_DOMAIN: u32 = 5;
pub const CAPSET_DRM: u32 = 6;

/// The configuration fields: events to read, to clear, scanouts, capability
/// sets.
pub const CFG_NUM_CAPSETS: u16 = 12;

/// A capability set's name.
#[must_use]
pub fn capset_name(id: u32) -> &'static str {
    match id {
        CAPSET_VIRGL => "virgl",
        CAPSET_VIRGL2 => "virgl2",
        CAPSET_GFXSTREAM_VULKAN => "gfxstream-vulkan",
        CAPSET_VENUS => "venus",
        CAPSET_CROSS_DOMAIN => "cross-domain",
        CAPSET_DRM => "drm",
        _ => "unknown",
    }
}

/// The control header: type, flags, fence, context, ring and padding.
pub const HEADER: usize = 24;
/// The most scanouts a device has.
pub const MAX_SCANOUTS: usize = 16;
/// The answer to `GET_DISPLAY_INFO`: a header and each scanout's rectangle,
/// whether it is enabled, and flags.
pub const DISPLAY_INFO: usize = HEADER + MAX_SCANOUTS * 24;
/// The answer to `GET_EDID`: a header, the size, padding, and the bytes.
pub const EDID_ANSWER: usize = HEADER + 8 + 1024;
/// One range of a resource's backing: address, length, padding.
pub const MEM_ENTRY: usize = 16;

/// A rectangle of pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// A command, without its backing entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    GetDisplayInfo,
    GetEdid {
        scanout: u32,
    },
    Create2d {
        resource: u32,
        format: u32,
        width: u32,
        height: u32,
    },
    Unref {
        resource: u32,
    },
    /// Resource 0 turns the scanout off.
    SetScanout {
        scanout: u32,
        resource: u32,
        rect: Rect,
    },
    Flush {
        resource: u32,
        rect: Rect,
    },
    /// Copies `rect` of the resource from its backing, whose first pixel of
    /// the rectangle is `offset` bytes in.
    TransferToHost {
        resource: u32,
        rect: Rect,
        offset: u64,
    },
    /// Followed by `entries` ranges.
    AttachBacking {
        resource: u32,
        entries: u32,
    },
    DetachBacking {
        resource: u32,
    },
    /// On the cursor queue: the image of `resource` (0: none), its hot
    /// spot, and where the hot spot is.
    UpdateCursor {
        scanout: u32,
        x: i32,
        y: i32,
        resource: u32,
        hot_x: i32,
        hot_y: i32,
    },
    /// Which capability set the host has at `index`.
    GetCapsetInfo {
        index: u32,
    },
    /// A rendering context `ctx` for capability set `capset`.
    CreateContext {
        ctx: u32,
        capset: u32,
    },
    DestroyContext {
        ctx: u32,
    },
    /// The data of capability set `id` at `version`.
    GetCapset {
        id: u32,
        version: u32,
    },
    /// Makes `resource` visible in context `ctx`.
    AttachToContext {
        ctx: u32,
        resource: u32,
    },
    DetachFromContext {
        ctx: u32,
        resource: u32,
    },
    /// A blob resource, with `entries` ranges after it for guest memory.
    CreateBlob {
        ctx: u32,
        resource: u32,
        mem: u32,
        flags: u32,
        entries: u32,
        blob_id: u64,
        size: u64,
    },
    /// The command stream that follows, for `ctx`; with a `fence` (not 0)
    /// the answer comes when it is done, on `ring` if it has one.
    Submit3d {
        ctx: u32,
        ring: Option<u8>,
        fence: u64,
        size: u32,
    },
    /// A host resource of a format the host's renderer knows (the classic
    /// 3D resource), for context `ctx`.
    Create3d {
        ctx: u32,
        resource: u32,
        /// target, format, bind, width, height, depth, array size, last
        /// level, samples, flags.
        params: [u32; 10],
    },
    /// Copies a box of the resource between the host's copy and the
    /// backing: `to_host` or from it. Done when answered, if `fence` (not
    /// 0) is its fence.
    Transfer3d {
        ctx: u32,
        resource: u32,
        to_host: bool,
        /// x, y, z, width, height, depth.
        boxed: [u32; 6],
        offset: u64,
        level: u32,
        stride: u32,
        layer_stride: u32,
        fence: u64,
    },
    /// Maps the host's blob at `offset` of the host-visible region.
    MapBlob {
        resource: u32,
        offset: u64,
    },
    UnmapBlob {
        resource: u32,
    },
    /// On the cursor queue: the same image elsewhere.
    MoveCursor {
        scanout: u32,
        x: i32,
        y: i32,
    },
}

impl Command {
    /// The request's bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HEADER + 32);
        let kind = match self {
            Self::GetDisplayInfo => CMD_GET_DISPLAY_INFO,
            Self::GetEdid { .. } => CMD_GET_EDID,
            Self::Create2d { .. } => CMD_RESOURCE_CREATE_2D,
            Self::Unref { .. } => CMD_RESOURCE_UNREF,
            Self::SetScanout { .. } => CMD_SET_SCANOUT,
            Self::Flush { .. } => CMD_RESOURCE_FLUSH,
            Self::TransferToHost { .. } => CMD_TRANSFER_TO_HOST_2D,
            Self::AttachBacking { .. } => CMD_RESOURCE_ATTACH_BACKING,
            Self::DetachBacking { .. } => CMD_RESOURCE_DETACH_BACKING,
            Self::GetCapsetInfo { .. } => CMD_GET_CAPSET_INFO,
            Self::CreateContext { .. } => CMD_CTX_CREATE,
            Self::DestroyContext { .. } => CMD_CTX_DESTROY,
            Self::GetCapset { .. } => CMD_GET_CAPSET,
            Self::AttachToContext { .. } => CMD_CTX_ATTACH_RESOURCE,
            Self::DetachFromContext { .. } => CMD_CTX_DETACH_RESOURCE,
            Self::CreateBlob { .. } => CMD_RESOURCE_CREATE_BLOB,
            Self::Create3d { .. } => CMD_RESOURCE_CREATE_3D,
            Self::Transfer3d { to_host: true, .. } => CMD_TRANSFER_TO_HOST_3D,
            Self::Transfer3d { to_host: false, .. } => CMD_TRANSFER_FROM_HOST_3D,
            Self::Submit3d { .. } => CMD_SUBMIT_3D,
            Self::MapBlob { .. } => CMD_RESOURCE_MAP_BLOB,
            Self::UnmapBlob { .. } => CMD_RESOURCE_UNMAP_BLOB,
            Self::UpdateCursor { .. } => CMD_UPDATE_CURSOR,
            Self::MoveCursor { .. } => CMD_MOVE_CURSOR,
        };
        b.extend_from_slice(&kind.to_le_bytes());
        b.resize(HEADER, 0);
        // The context is in the header (after the flags and the fence).
        if let Self::CreateContext { ctx, .. }
        | Self::DestroyContext { ctx }
        | Self::AttachToContext { ctx, .. }
        | Self::DetachFromContext { ctx, .. }
        | Self::CreateBlob { ctx, .. }
        | Self::Create3d { ctx, .. }
        | Self::Transfer3d { ctx, .. }
        | Self::Submit3d { ctx, .. } = *self
        {
            b[16..20].copy_from_slice(&ctx.to_le_bytes());
        }
        if let Self::Transfer3d { fence, .. } = *self
            && fence != 0
        {
            b[4..8].copy_from_slice(&FLAG_FENCE.to_le_bytes());
            b[8..16].copy_from_slice(&fence.to_le_bytes());
        }
        if let Self::Submit3d { ring, fence, .. } = *self
            && fence != 0
        {
            let mut flags = FLAG_FENCE;
            if let Some(r) = ring {
                flags |= FLAG_INFO_RING_IDX;
                b[20] = r;
            }
            b[4..8].copy_from_slice(&flags.to_le_bytes());
            b[8..16].copy_from_slice(&fence.to_le_bytes());
        }
        let mut words = |w: &[u32]| {
            for v in w {
                b.extend_from_slice(&v.to_le_bytes());
            }
        };
        match *self {
            Self::GetDisplayInfo => {}
            Self::GetEdid { scanout } => words(&[scanout, 0]),
            Self::Create2d {
                resource,
                format,
                width,
                height,
            } => words(&[resource, format, width, height]),
            Self::Unref { resource } | Self::DetachBacking { resource } => words(&[resource, 0]),
            Self::SetScanout {
                scanout,
                resource,
                rect: r,
            } => words(&[r.x, r.y, r.w, r.h, scanout, resource]),
            Self::Flush { resource, rect: r } => words(&[r.x, r.y, r.w, r.h, resource, 0]),
            Self::TransferToHost {
                resource,
                rect: r,
                offset,
            } => {
                words(&[r.x, r.y, r.w, r.h]);
                #[allow(clippy::cast_possible_truncation, reason = "the two halves")]
                words(&[offset as u32, (offset >> 32) as u32, resource, 0]);
            }
            Self::AttachBacking { resource, entries } => words(&[resource, entries]),
            Self::GetCapsetInfo { index } => words(&[index, 0]),
            // The name's length and the capability set (`context_init`'s
            // low byte), then the 64 bytes of the name.
            Self::CreateContext { capset, .. } => {
                words(&[0, capset & 0xff]);
                b.resize(HEADER + 8 + 64, 0);
            }
            Self::DestroyContext { .. } => words(&[]),
            Self::GetCapset { id, version } => words(&[id, version]),
            Self::AttachToContext { resource, .. } | Self::DetachFromContext { resource, .. } => {
                words(&[resource, 0]);
            }
            Self::CreateBlob {
                resource,
                mem,
                flags,
                entries,
                blob_id,
                size,
                ..
            } => {
                words(&[resource, mem, flags, entries]);
                #[allow(clippy::cast_possible_truncation, reason = "the two halves")]
                words(&[
                    blob_id as u32,
                    (blob_id >> 32) as u32,
                    size as u32,
                    (size >> 32) as u32,
                ]);
            }
            Self::Create3d {
                resource, params, ..
            } => {
                words(&[resource]);
                words(&params);
                words(&[0]);
            }
            Self::Transfer3d {
                resource,
                boxed,
                offset,
                level,
                stride,
                layer_stride,
                ..
            } => {
                words(&boxed);
                #[allow(clippy::cast_possible_truncation, reason = "the two halves")]
                words(&[offset as u32, (offset >> 32) as u32]);
                words(&[resource, level, stride, layer_stride]);
            }
            Self::Submit3d { size, .. } => words(&[size, 0]),
            Self::MapBlob { resource, offset } => {
                #[allow(clippy::cast_possible_truncation, reason = "the two halves")]
                words(&[resource, 0, offset as u32, (offset >> 32) as u32]);
            }
            Self::UnmapBlob { resource } => words(&[resource, 0]),
            // The position, then the resource and its hot spot; negative
            // positions are the same bits.
            Self::UpdateCursor {
                scanout,
                x,
                y,
                resource,
                hot_x,
                hot_y,
            } => words(&[
                scanout,
                x.cast_unsigned(),
                y.cast_unsigned(),
                0,
                resource,
                hot_x.cast_unsigned(),
                hot_y.cast_unsigned(),
                0,
            ]),
            Self::MoveCursor { scanout, x, y } => {
                words(&[scanout, x.cast_unsigned(), y.cast_unsigned(), 0, 0, 0, 0, 0]);
            }
        }
        b
    }

    /// The size of the answer it expects.
    #[must_use]
    pub fn answer_len(&self) -> usize {
        match self {
            Self::GetDisplayInfo => DISPLAY_INFO,
            Self::GetEdid { .. } => EDID_ANSWER,
            Self::GetCapsetInfo { .. } => HEADER + 16,
            Self::MapBlob { .. } => HEADER + 8,
            _ => HEADER,
        }
    }
}

/// The ranges of physical memory behind the pages at `pages` (each `page`
/// bytes), with neighbors joined, as `ATTACH_BACKING` takes them.
#[must_use]
pub fn ranges(pages: &[u64], page: u32) -> Vec<(u64, u32)> {
    let mut out: Vec<(u64, u32)> = Vec::new();
    for &p in pages {
        match out.last_mut() {
            Some((at, len)) if *at + u64::from(*len) == p && len.checked_add(page).is_some() => {
                *len += page;
            }
            _ => out.push((p, page)),
        }
    }
    out
}

/// The entries' bytes.
#[must_use]
pub fn encode_ranges(r: &[(u64, u32)]) -> Vec<u8> {
    let mut b = Vec::with_capacity(r.len() * MEM_ENTRY);
    for &(addr, len) in r {
        b.extend_from_slice(&addr.to_le_bytes());
        b.extend_from_slice(&len.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
    }
    b
}

fn word(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// An answer's type.
#[must_use]
pub fn answer_type(b: &[u8]) -> u32 {
    word(b, 0).unwrap_or(0)
}

/// The enabled scanouts of a `GET_DISPLAY_INFO` answer: number, width and
/// height. Empty for any other answer.
#[must_use]
pub fn display_info(b: &[u8]) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::new();
    if answer_type(b) != RESP_OK_DISPLAY_INFO {
        return out;
    }
    for (n, i) in (0u32..).zip(0..MAX_SCANOUTS) {
        let at = HEADER + i * 24;
        if let (Some(w), Some(h), Some(on)) = (word(b, at + 8), word(b, at + 12), word(b, at + 16))
            && on != 0
        {
            out.push((n, w, h));
        }
    }
    out
}

/// A `GET_CAPSET_INFO` answer: the set's number, its highest version and
/// the size of its data.
#[must_use]
pub fn capset_info(b: &[u8]) -> Option<(u32, u32, u32)> {
    if answer_type(b) != RESP_OK_CAPSET_INFO {
        return None;
    }
    Some((word(b, HEADER)?, word(b, HEADER + 4)?, word(b, HEADER + 8)?))
}

/// What a `MAP_BLOB` answer says of how to map the blob (`map_info`).
#[must_use]
pub fn map_info(b: &[u8]) -> Option<u32> {
    if answer_type(b) != RESP_OK_MAP_INFO {
        return None;
    }
    word(b, HEADER)
}

/// The data of a `GET_CAPSET` answer.
#[must_use]
pub fn capset_data(b: &[u8]) -> Option<&[u8]> {
    if answer_type(b) != RESP_OK_CAPSET {
        return None;
    }
    b.get(HEADER..)
}

/// The display identification data of a `GET_EDID` answer.
#[must_use]
pub fn edid(b: &[u8]) -> Option<&[u8]> {
    if answer_type(b) != RESP_OK_EDID {
        return None;
    }
    let n = usize::try_from(word(b, HEADER)?).ok()?;
    b.get(HEADER + 8..)?
        .get(..n.min(1024))
        .filter(|e| !e.is_empty())
}

/// The device's name for a pixel format (§5.7.6.8, "resource formats": the
/// bytes in memory order).
#[must_use]
pub fn resource_format(f: Fourcc) -> Option<u32> {
    Some(match f {
        format::ARGB8888 => 1,
        format::XRGB8888 => 2,
        format::ABGR8888 => 67,
        format::XBGR8888 => 134,
        _ => return None,
    })
}
