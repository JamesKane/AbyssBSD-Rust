// SPDX-License-Identifier: BSD-2-Clause
//! The 3D side of the virtio GPU: what a program opens the render node for.
//! The requests are those Mesa's Vulkan driver for this device (Venus) makes
//! (`virtgpu_drm.h`): a context for a capability set of the host's, command
//! streams for it, blob resources the host allocates and maps into the
//! host-visible region, and fences for the streams' end.
//!
//! Behavior reference: virtio 1.2 §5.7 (the 3D commands), `virtgpu_drm.h`.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use abi::errno::Errno;
use drm::gem::{Gem, Placement};
use drm::{Fence, IoctlCx};
use sync::SpinLock;
use virtio::VirtioDevice;
use vm::object::MemAttr;

use crate::display::Host;
use crate::proto::{self, Command};
use crate::queue::Control;
use crate::region::Region;

/// The request numbers (`DRM_COMMAND_BASE` and the driver's number).
const BASE: u8 = 0x40;
const NR_MAP: u8 = BASE + 0x01;
const NR_EXECBUFFER: u8 = BASE + 0x02;
const NR_GETPARAM: u8 = BASE + 0x03;
const NR_RESOURCE_CREATE: u8 = BASE + 0x04;
const NR_RESOURCE_INFO: u8 = BASE + 0x05;
const NR_TRANSFER_FROM_HOST: u8 = BASE + 0x06;
const NR_TRANSFER_TO_HOST: u8 = BASE + 0x07;
const NR_WAIT: u8 = BASE + 0x08;
const NR_GET_CAPS: u8 = BASE + 0x09;
const NR_CREATE_BLOB: u8 = BASE + 0x0a;
const NR_CONTEXT_INIT: u8 = BASE + 0x0b;

/// `GETPARAM` parameters.
const PARAM_3D_FEATURES: u64 = 1;
const PARAM_CAPSET_QUERY_FIX: u64 = 2;
const PARAM_RESOURCE_BLOB: u64 = 3;
const PARAM_HOST_VISIBLE: u64 = 4;
const PARAM_CROSS_DEVICE: u64 = 5;
const PARAM_CONTEXT_INIT: u64 = 6;
const PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;
const PARAM_EXPLICIT_DEBUG_NAME: u64 = 8;

/// `CONTEXT_INIT` parameters.
const CTX_PARAM_CAPSET_ID: u64 = 1;
const CTX_PARAM_NUM_RINGS: u64 = 2;
const CTX_PARAM_POLL_RINGS_MASK: u64 = 3;
const CTX_PARAM_DEBUG_NAME: u64 = 4;

/// `EXECBUFFER` flags.
const EXECBUF_FENCE_FD_IN: u32 = 1;
const EXECBUF_FENCE_FD_OUT: u32 = 2;
const EXECBUF_RING_IDX: u32 = 4;
const EXECBUF_SYNCOBJ_RESET: u32 = 1;

/// The most a command stream may be: a program's bad size is refused.
const MAX_STREAM: u32 = 8 << 20;
/// The most rings a context has.
const MAX_RINGS: u64 = 64;
/// The most synchronisation objects one request names.
const MAX_SYNCOBJS: u32 = 4096;
/// The most bytes of capability set a request reads.
const MAX_CAPSET: u32 = 1 << 20;
/// The most blob handles one request attaches.
const MAX_HANDLES: u32 = 4096;
/// The largest classic resource a request makes, in bytes.
const MAX_RESOURCE: u32 = 256 << 20;
/// `WAIT` flag: do not wait, say busy.
const WAIT_NOWAIT: u32 = 1;
/// How long a request waits on a fence it was given, in seconds.
const WAIT_SECONDS: u32 = 120;

fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |s| {
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    if let Some(s) = b.get_mut(at..at + 4) {
        s.copy_from_slice(&v.to_le_bytes());
    }
}

fn put_u64(b: &mut [u8], at: usize, v: u64) {
    if let Some(s) = b.get_mut(at..at + 8) {
        s.copy_from_slice(&v.to_le_bytes());
    }
}

/// A capability set the host has.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Capset {
    pub(crate) id: u32,
    pub(crate) version: u32,
    pub(crate) size: u32,
}

/// What the 3D requests share.
pub(crate) struct ThreeD {
    host: Arc<Control>,
    unit: u32,
    capsets: Vec<Capset>,
    /// The host-visible region, if the device has one.
    region: Option<Region>,
    caps: SpinLock<Vec<CapsetEntry>>,
    next_ctx: AtomicU32,
    next_res: AtomicU32,
    next_fence: AtomicU64,
    /// The context of each open file.
    files: SpinLock<BTreeMap<u64, u32>>,
    /// The resources attached to each file's context.
    attached: SpinLock<BTreeMap<(u64, u32), ()>>,
}

impl core::fmt::Debug for ThreeD {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "ThreeD(vtgpu{})", self.unit)
    }
}

impl ThreeD {
    /// Looks at what the host offers: its capability sets, and the region
    /// it maps buffers into. `None` if it has no 3D, no blobs, or no
    /// contexts to make by capability set.
    pub(crate) fn probe(
        host: &Arc<Control>,
        dev: &VirtioDevice,
        unit: u32,
        features: u64,
    ) -> Option<Arc<Self>> {
        let need = proto::F_VIRGL | proto::F_RESOURCE_BLOB | proto::F_CONTEXT_INIT;
        if features & need != need {
            return None;
        }
        let n = dev.config32(proto::CFG_NUM_CAPSETS).min(16);
        let mut capsets = Vec::new();
        for index in 0..n {
            if let Some((id, version, size)) = host
                .ask(Command::GetCapsetInfo { index })
                .and_then(|a| proto::capset_info(&a))
            {
                bus::manager().log(format_args!(
                    "vtgpu{unit}: capability set {id} ({}), version {version}, {size} bytes",
                    proto::capset_name(id)
                ));
                capsets.push(Capset { id, version, size });
            }
        }
        let region = dev
            .shared_memory(proto::SHM_ID_HOST_VISIBLE)
            .map(|r| Region::new(r.phys, r.len));
        match &region {
            Some(r) => bus::manager().log(format_args!(
                "vtgpu{unit}: {} MiB of host-visible memory",
                r.len() >> 20
            )),
            None => bus::manager().log(format_args!("vtgpu{unit}: no host-visible memory")),
        }
        Some(Arc::new(Self {
            host: Arc::clone(host),
            unit,
            capsets,
            region,
            caps: SpinLock::new(Vec::new()),
            next_ctx: AtomicU32::new(1),
            next_res: AtomicU32::new(0x2000_0000),
            next_fence: AtomicU64::new(0),
            files: SpinLock::new(BTreeMap::new()),
            attached: SpinLock::new(BTreeMap::new()),
        }))
    }

    /// Says what went wrong, for the first few times.
    fn complain(&self, args: core::fmt::Arguments<'_>) {
        static TIMES: AtomicU32 = AtomicU32::new(0);
        if TIMES.fetch_add(1, Ordering::Relaxed) < 16 {
            bus::manager().log(format_args!("vtgpu{}: {args}", self.unit));
        }
    }

    /// Whether the host has capability set `id`.
    pub(crate) fn has_capset(&self, id: u32) -> bool {
        self.capsets.iter().any(|c| c.id == id)
    }

    /// A request on the render side.
    pub(crate) fn ioctl(
        self: &Arc<Self>,
        cx: &IoctlCx<'_>,
        nr: u8,
        arg: &mut [u8],
    ) -> Result<usize, Errno> {
        match nr {
            NR_GETPARAM => self.getparam(cx, arg),
            NR_GET_CAPS => self.get_caps(cx, arg),
            NR_CONTEXT_INIT => self.context_init(cx, arg),
            NR_CREATE_BLOB => self.create_blob(cx, arg),
            NR_RESOURCE_CREATE => self.resource_create(cx, arg),
            NR_TRANSFER_TO_HOST => self.transfer(cx, arg, true),
            NR_TRANSFER_FROM_HOST => self.transfer(cx, arg, false),
            NR_RESOURCE_INFO => self.resource_info(cx, arg),
            NR_MAP => self.map(cx, arg),
            NR_EXECBUFFER => self.execbuffer(cx, arg),
            NR_WAIT => self.wait_buffer(cx, arg),
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    /// A file closed: its context goes.
    pub(crate) fn file_closed(&self, file: u64) {
        self.attached.lock().retain(|&(f, _), ()| f != file);
        let ctx = self.files.lock().remove(&file);
        if let Some(ctx) = ctx {
            self.host
                .send(Command::DestroyContext { ctx }, Vec::new(), None);
        }
    }

    fn getparam(&self, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let value = match u64_at(arg, 0) {
            PARAM_3D_FEATURES
            | PARAM_CAPSET_QUERY_FIX
            | PARAM_RESOURCE_BLOB
            | PARAM_CONTEXT_INIT
            | PARAM_EXPLICIT_DEBUG_NAME => 1,
            PARAM_HOST_VISIBLE => u64::from(self.region.is_some()),
            PARAM_CROSS_DEVICE => 0,
            PARAM_SUPPORTED_CAPSET_IDS => self
                .capsets
                .iter()
                .filter(|c| c.id < 32)
                .fold(0, |m, c| m | 1u64 << c.id),
            _ => return Err(Errno::EINVAL),
        };
        // Four bytes: what the other side of this request writes.
        cx.copy_out(
            u64_at(arg, 8),
            &u32::try_from(value).unwrap_or(u32::MAX).to_le_bytes(),
        )?;
        Ok(0)
    }

    fn get_caps(&self, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let (id, version, addr, size) = (
            u32_at(arg, 0),
            u32_at(arg, 4),
            u64_at(arg, 8),
            u32_at(arg, 16),
        );
        let set = self
            .capsets
            .iter()
            .find(|c| c.id == id)
            .ok_or(Errno::EINVAL)?;
        if version > set.version || set.size > MAX_CAPSET {
            return Err(Errno::EINVAL);
        }
        let cached = self
            .caps
            .lock()
            .iter()
            .find(|(k, _)| *k == (id, version))
            .map(|(_, d)| Arc::clone(d));
        let data = match cached {
            Some(d) => d,
            None => {
                let len = proto::HEADER + set.size as usize;
                let a = self
                    .host
                    .ask_len(Command::GetCapset { id, version }, &[], len)
                    .ok_or(Errno::EIO)?;
                let d = Arc::new(proto::capset_data(&a).ok_or(Errno::EIO)?.to_vec());
                self.caps.lock().push(((id, version), Arc::clone(&d)));
                d
            }
        };
        let n = data.len().min(size as usize);
        cx.copy_out(addr, &data[..n])?;
        Ok(0)
    }

    /// The file's context, made for capability set `capset` if it has none.
    fn make_context(&self, file: u64, capset: u32) -> Result<u32, Errno> {
        if let Some(&c) = self.files.lock().get(&file) {
            return Ok(c);
        }
        let ctx = self.next_ctx.fetch_add(1, Ordering::Relaxed);
        if !self.host.run(Command::CreateContext { ctx, capset }, &[]) {
            return Err(Errno::EINVAL);
        }
        let mut files = self.files.lock();
        if files.contains_key(&file) {
            drop(files);
            self.host
                .send(Command::DestroyContext { ctx }, Vec::new(), None);
            return Err(Errno::EEXIST);
        }
        files.insert(file, ctx);
        Ok(ctx)
    }

    fn context_init(&self, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let (n, ptr) = (u32_at(arg, 0), u64_at(arg, 8));
        if n > 64 {
            return Err(Errno::EINVAL);
        }
        let mut raw = alloc::vec![0u8; n as usize * 16];
        if n > 0 {
            cx.copy_in(&mut raw, ptr)?;
        }
        let mut capset = 0;
        for p in raw.as_chunks::<16>().0 {
            let (param, value) = (u64_at(p, 0), u64_at(p, 8));
            match param {
                CTX_PARAM_CAPSET_ID => {
                    capset = u32::try_from(value).map_err(|_| Errno::EINVAL)?;
                    if !self.has_capset(capset) {
                        return Err(Errno::EINVAL);
                    }
                }
                CTX_PARAM_NUM_RINGS if value == 0 || value > MAX_RINGS => {
                    return Err(Errno::EINVAL);
                }
                CTX_PARAM_NUM_RINGS | CTX_PARAM_DEBUG_NAME => {}
                // Fence events are not delivered: a mask that wants them is
                // refused.
                CTX_PARAM_POLL_RINGS_MASK if value != 0 => return Err(Errno::EINVAL),
                CTX_PARAM_POLL_RINGS_MASK => {}
                _ => return Err(Errno::EINVAL),
            }
        }
        if self.files.lock().contains_key(&cx.file_id()) {
            return Err(Errno::EEXIST);
        }
        self.make_context(cx.file_id(), capset).map(|_| 0)
    }

    /// The file's context, made for no capability set if it has none (a
    /// program that never said which renderer it wants).
    fn context(&self, cx: &IoctlCx<'_>) -> Result<u32, Errno> {
        self.make_context(cx.file_id(), 0)
    }

    fn create_blob(self: &Arc<Self>, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let (mem, flags, size) = (u32_at(arg, 0), u32_at(arg, 4), u64_at(arg, 16));
        let (cmd_size, cmd, blob_id) = (u32_at(arg, 28), u64_at(arg, 32), u64_at(arg, 40));
        let known =
            proto::BLOB_FLAG_MAPPABLE | proto::BLOB_FLAG_SHAREABLE | proto::BLOB_FLAG_CROSS_DEVICE;
        // Only the host's own memory: guest memory for the host is not
        // offered, so a stream's blob is the host's.
        if mem != proto::BLOB_MEM_HOST3D
            || flags & !known != 0
            || flags & proto::BLOB_FLAG_CROSS_DEVICE != 0
            || size == 0
            || u32_at(arg, 24) != 0
            || cmd_size > MAX_STREAM
        {
            return Err(Errno::EINVAL);
        }
        let ctx = self.context(cx)?;
        let mappable = flags & proto::BLOB_FLAG_MAPPABLE != 0;
        let region = match (&self.region, mappable) {
            (Some(r), true) if size <= r.len() => Some(r),
            (_, true) => {
                self.complain(format_args!("blob of {size} bytes does not fit the region"));
                return Err(Errno::ENOMEM);
            }
            _ => None,
        };
        // The stream that makes the host's memory comes first: the host
        // knows `blob_id` once it has run.
        if cmd_size > 0 {
            let mut stream = alloc::vec![0u8; cmd_size as usize];
            cx.copy_in(&mut stream, cmd)?;
            let c = Command::Submit3d {
                ctx,
                ring: None,
                fence: 0,
                size: cmd_size,
            };
            if !self.host.send(c, stream, None) {
                return Err(Errno::EIO);
            }
        }
        let res = self.next_res.fetch_add(1, Ordering::Relaxed);
        let offset = match region {
            Some(r) => match r.alloc(size) {
                Some(o) => Some(o),
                None => {
                    // Ranges of buffers just closed are the host's until it
                    // has answered: wait for everything sent so far.
                    self.barrier(cx, ctx)?;
                    Some(r.alloc(size).ok_or(Errno::ENOMEM)?)
                }
            },
            None => None,
        };
        // A range taken is given back if anything below fails.
        let mut blob = Blob {
            res,
            size,
            mem,
            flags,
            offset,
            created: false,
            mapped: false,
            three: Arc::clone(self),
        };
        let c = Command::CreateBlob {
            ctx,
            resource: res,
            mem,
            flags,
            entries: 0,
            blob_id,
            size,
        };
        match self.host.code(c, &[]) {
            Some(proto::RESP_OK_NODATA) => {}
            code => {
                self.complain(format_args!(
                    "creating blob {blob_id} ({size} bytes, flags {flags:#x}): answer {code:x?}"
                ));
                return Err(Errno::ENOMEM);
            }
        }
        blob.created = true;
        let (handle, gem) = if let (Some(off), Some(r)) = (offset, region) {
            let a = self
                .host
                .ask(Command::MapBlob {
                    resource: res,
                    offset: off,
                })
                .ok_or(Errno::EIO)?;
            let Some(info) = proto::map_info(&a) else {
                self.complain(format_args!(
                    "mapping blob {blob_id}: answer {:#x}",
                    proto::answer_type(&a)
                ));
                return Err(Errno::ENOMEM);
            };
            blob.mapped = true;
            let attr = match info & proto::MAP_CACHE_MASK {
                proto::MAP_CACHE_WC => MemAttr::WriteCombining,
                proto::MAP_CACHE_UNCACHED => MemAttr::Device,
                _ => MemAttr::WriteBack,
            };
            let pfn = vm::Pfn(r.phys(off) / addr::PAGE_SIZE);
            cx.new_device_gem_with(size, pfn, Arc::new(blob), attr)?
        } else {
            cx.new_tagged_gem(size, Placement::SYSTEM_COHERENT, Arc::new(blob))?
        };
        put_u32(arg, 8, handle);
        put_u32(arg, 12, res);
        let _ = gem;
        Ok(0)
    }

    /// Makes resource `res` visible in the file's context, once (a buffer
    /// is attached when the file first names it: its creation, or its
    /// import from a descriptor).
    fn attach(&self, file: u64, res: u32) {
        let ctx = self.files.lock().get(&file).copied();
        if let Some(ctx) = ctx
            && self.attached.lock().insert((file, res), ()).is_none()
        {
            self.host.send(
                Command::AttachToContext { ctx, resource: res },
                Vec::new(),
                None,
            );
        }
    }

    fn resource_info(&self, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let gem = cx.gem(u32_at(arg, 0)).ok_or(Errno::ENOENT)?;
        let (res, size, mem) = if let Some(b) = blob_of(&gem) {
            (b.res, b.size, b.mem)
        } else if let Some(c) = classic_of(&gem) {
            (c.res, u64::from(c.size), 0)
        } else {
            return Err(Errno::EINVAL);
        };
        self.attach(cx.file_id(), res);
        put_u32(arg, 4, res);
        put_u32(arg, 8, u32::try_from(size).unwrap_or(u32::MAX));
        put_u32(arg, 12, mem);
        Ok(0)
    }

    /// A resource of a format the host's renderer knows, with guest memory
    /// behind it for transfers.
    fn resource_create(self: &Arc<Self>, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let mut params = [0u32; 10];
        for (i, p) in params.iter_mut().enumerate() {
            *p = u32_at(arg, i * 4);
        }
        let size = u32_at(arg, 48);
        if size == 0 || size > MAX_RESOURCE || params[3] == 0 || params[4] == 0 {
            return Err(Errno::EINVAL);
        }
        let ctx = self.files.lock().get(&cx.file_id()).copied().unwrap_or(0);
        let res = self.next_res.fetch_add(1, Ordering::Relaxed);
        let classic = Arc::new(Classic {
            res,
            size,
            three: Arc::clone(self),
            created: core::sync::atomic::AtomicBool::new(false),
            keep: SpinLock::new(None),
            last: SpinLock::new(None),
        });
        let (handle, gem) = cx.new_tagged_gem(
            u64::from(size),
            Placement::SYSTEM_COHERENT,
            Arc::clone(&classic) as _,
        )?;
        let made = self.host.run(
            Command::Create3d {
                ctx,
                resource: res,
                params,
            },
            &[],
        );
        if !made {
            cx.close_handle(handle);
            self.complain(format_args!(
                "creating resource {res} ({size} bytes) failed"
            ));
            return Err(Errno::ENOMEM);
        }
        classic.created.store(true, Ordering::Release);
        // The device is given the pages it transfers from and to.
        let Some((pages, keep)) = self.host.backing(&gem) else {
            cx.close_handle(handle);
            return Err(Errno::ENOMEM);
        };
        let ranges = proto::ranges(&pages, 4096);
        let entries = u32::try_from(ranges.len()).map_err(|_| Errno::ENOMEM)?;
        *classic.keep.lock() = Some(Arc::clone(&keep));
        self.host.send(
            Command::AttachBacking {
                resource: res,
                entries,
            },
            proto::encode_ranges(&ranges),
            Some(keep),
        );
        self.attach(cx.file_id(), res);
        put_u32(arg, 40, handle);
        put_u32(arg, 44, res);
        Ok(0)
    }

    /// Copies a box of a classic resource to or from the host.
    fn transfer(&self, cx: &IoctlCx<'_>, arg: &mut [u8], to_host: bool) -> Result<usize, Errno> {
        let gem = cx.gem(u32_at(arg, 0)).ok_or(Errno::ENOENT)?;
        let c = classic_of(&gem).ok_or(Errno::EINVAL)?;
        let ctx = self.files.lock().get(&cx.file_id()).copied().unwrap_or(0);
        let mut boxed = [0u32; 6];
        for (i, b) in boxed.iter_mut().enumerate() {
            *b = u32_at(arg, 4 + i * 4);
        }
        let fence = self.next_fence.fetch_add(1, Ordering::Relaxed) + 1;
        let cmd = Command::Transfer3d {
            ctx,
            resource: c.res,
            to_host,
            boxed,
            offset: u64::from(u32_at(arg, 32)),
            level: u32_at(arg, 28),
            stride: u32_at(arg, 36),
            layer_stride: u32_at(arg, 40),
            fence,
        };
        let done = self.host.send_fenced(cmd, &[], None).ok_or(Errno::EIO)?;
        *c.last.lock() = Some(done);
        Ok(0)
    }

    /// Returns when the host has answered everything sent before it (a
    /// fence-only submission on the context), so what it let go of is free.
    fn barrier(&self, cx: &IoctlCx<'_>, ctx: u32) -> Result<(), Errno> {
        let id = self.next_fence.fetch_add(1, Ordering::Relaxed) + 1;
        let c = Command::Submit3d {
            ctx,
            ring: None,
            fence: id,
            size: 0,
        };
        let done = self.host.send_fenced(c, &[], None).ok_or(Errno::EIO)?;
        let fence: Arc<dyn Fence> = done;
        Self::wait(cx, &fence)?;
        self.host.poll();
        Ok(())
    }

    /// `WAIT`: the buffer's last use by the host has finished.
    fn wait_buffer(&self, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let gem = cx.gem(u32_at(arg, 0)).ok_or(Errno::ENOENT)?;
        let Some(c) = classic_of(&gem) else {
            return Ok(0);
        };
        let last = c.last.lock().clone();
        let Some(last) = last else {
            return Ok(0);
        };
        let fence: Arc<dyn Fence> = last;
        if fence.signaled() {
            return Ok(0);
        }
        if u32_at(arg, 4) & WAIT_NOWAIT != 0 {
            return Err(Errno::EBUSY);
        }
        Self::wait(cx, &fence).map(|()| 0)
    }

    fn map(&self, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let gem = cx.gem(u32_at(arg, 8)).ok_or(Errno::ENOENT)?;
        let blob = blob_of(&gem).ok_or(Errno::EINVAL)?;
        if !blob.mapped {
            return Err(Errno::EINVAL);
        }
        put_u64(arg, 0, gem.mmap_offset());
        Ok(0)
    }

    /// Waits for `fence` as long as a request may.
    fn wait(cx: &IoctlCx<'_>, fence: &Arc<dyn Fence>) -> Result<(), Errno> {
        for _ in 0..WAIT_SECONDS {
            if fence.signaled() || fence.wait(cx.sleepable(), 1_000_000_000) {
                return Ok(());
            }
        }
        Err(Errno::ETIMEDOUT)
    }

    fn execbuffer(&self, cx: &IoctlCx<'_>, arg: &mut [u8]) -> Result<usize, Errno> {
        let flags = u32_at(arg, 0);
        let size = u32_at(arg, 4);
        let (command, bo_handles) = (u64_at(arg, 8), u64_at(arg, 16));
        let num_bo = u32_at(arg, 24);
        let fence_fd = u32_at(arg, 28).cast_signed();
        let (ring, stride) = (u32_at(arg, 32), u32_at(arg, 36));
        let (num_in, num_out) = (u32_at(arg, 40), u32_at(arg, 44));
        let (in_at, out_at) = (u64_at(arg, 48), u64_at(arg, 56));
        let known = EXECBUF_FENCE_FD_IN | EXECBUF_FENCE_FD_OUT | EXECBUF_RING_IDX;
        if flags & !known != 0
            || size > MAX_STREAM
            || num_bo > MAX_HANDLES
            || num_in > MAX_SYNCOBJS
            || num_out > MAX_SYNCOBJS
            || (num_in + num_out > 0 && stride < 16)
            || (flags & EXECBUF_RING_IDX != 0 && u64::from(ring) >= MAX_RINGS)
        {
            return Err(Errno::EINVAL);
        }
        let ctx = self.context(cx)?;
        let mut stream = alloc::vec![0u8; size as usize];
        // No commands is a fence alone: it ends when the earlier work on
        // the ring has (a queue's wait for idle).
        if size > 0 {
            cx.copy_in(&mut stream, command)?;
        }
        // What it waits for first.
        if flags & EXECBUF_FENCE_FD_IN != 0 {
            let f = cx.import_sync_file(fence_fd)?;
            Self::wait(cx, &f)?;
        }
        let read_syncobjs = |at: u64, n: u32| -> Result<Vec<(u32, u32, u64)>, Errno> {
            let mut out = Vec::new();
            let mut one = alloc::vec![0u8; stride.max(16) as usize];
            for i in 0..u64::from(n) {
                cx.copy_in(&mut one, at + i * u64::from(stride))?;
                out.push((u32_at(&one, 0), u32_at(&one, 4), u64_at(&one, 8)));
            }
            Ok(out)
        };
        for (handle, sflags, point) in read_syncobjs(in_at, num_in)? {
            if sflags & !EXECBUF_SYNCOBJ_RESET != 0 {
                return Err(Errno::EINVAL);
            }
            let slot = cx.syncobj(handle).ok_or(Errno::ENOENT)?;
            let fence = if point != 0 {
                slot.find(point)?
            } else {
                slot.fence()
            };
            if let Some(f) = fence {
                Self::wait(cx, &f)?;
            }
            if sflags & EXECBUF_SYNCOBJ_RESET != 0 {
                slot.set(None);
            }
        }
        let outs = read_syncobjs(out_at, num_out)?;
        for (handle, sflags, _) in &outs {
            if *sflags != 0 || cx.syncobj(*handle).is_none() {
                return Err(Errno::ENOENT);
            }
        }
        // The buffers it names are made visible to the context.
        if num_bo > 0 {
            let mut raw = alloc::vec![0u8; num_bo as usize * 4];
            cx.copy_in(&mut raw, bo_handles)?;
            for h in raw.as_chunks::<4>().0 {
                let gem = cx.gem(u32_at(h, 0)).ok_or(Errno::ENOENT)?;
                let res = blob_of(&gem)
                    .map(|b| b.res)
                    .or_else(|| classic_of(&gem).map(|c| c.res));
                if let Some(res) = res {
                    self.attach(cx.file_id(), res);
                }
            }
        }
        let ring = if flags & EXECBUF_RING_IDX != 0 {
            Some(u8::try_from(ring).map_err(|_| Errno::EINVAL)?)
        } else {
            None
        };
        let wanted = flags & EXECBUF_FENCE_FD_OUT != 0 || !outs.is_empty();
        if !wanted && size == 0 {
            return Ok(0);
        }
        if !wanted {
            let c = Command::Submit3d {
                ctx,
                ring,
                fence: 0,
                size,
            };
            return if self.host.send(c, stream, None) {
                Ok(0)
            } else {
                Err(Errno::EIO)
            };
        }
        let id = self.next_fence.fetch_add(1, Ordering::Relaxed) + 1;
        let c = Command::Submit3d {
            ctx,
            ring,
            fence: id,
            size,
        };
        let done = self.host.send_fenced(c, &stream, None).ok_or(Errno::EIO)?;
        let fence: Arc<dyn Fence> = done;
        for (handle, _, point) in outs {
            let slot = cx.syncobj(handle).ok_or(Errno::ENOENT)?;
            if point != 0 {
                slot.add_point(point, Arc::clone(&fence))?;
            } else {
                slot.set(Some(Arc::clone(&fence)));
            }
        }
        if flags & EXECBUF_FENCE_FD_OUT != 0 {
            let fd = cx.export_sync_file(fence)?;
            put_u32(arg, 28, fd.cast_unsigned());
        }
        Ok(0)
    }
}

/// A resource the host made: given back (and its range of the host-visible
/// region) when the last handle to it goes.
struct Blob {
    res: u32,
    size: u64,
    mem: u32,
    flags: u32,
    /// Where it is in the host-visible region.
    offset: Option<u64>,
    /// The host made it.
    created: bool,
    /// The host mapped it at `offset`.
    mapped: bool,
    three: Arc<ThreeD>,
}

/// A capability set the host described: its (identifier, version) and data.
type CapsetEntry = ((u32, u32), Arc<Vec<u8>>);

/// A classic resource: the host's copy of a buffer with guest pages behind
/// it, which the program moves between them with transfers. Given back when
/// the last handle goes.
struct Classic {
    res: u32,
    size: u32,
    three: Arc<ThreeD>,
    /// The host made it.
    created: core::sync::atomic::AtomicBool,
    /// The pages the device holds, and what keeps them valid.
    keep: SpinLock<Option<Arc<dyn Any + Send + Sync>>>,
    /// The last transfer's end.
    last: SpinLock<Option<Arc<crate::queue::Completion>>>,
}

impl Drop for Classic {
    fn drop(&mut self) {
        if !self.created.load(Ordering::Acquire) {
            return;
        }
        let host = &self.three.host;
        let keep = self.keep.lock().take();
        host.send(
            Command::DetachBacking { resource: self.res },
            Vec::new(),
            None,
        );
        host.send(Command::Unref { resource: self.res }, Vec::new(), keep);
    }
}

/// The classic resource a buffer is.
fn classic_of(gem: &Arc<Gem>) -> Option<Arc<Classic>> {
    gem.tag()?.clone().downcast::<Classic>().ok()
}

/// The host's resource a scanout can show directly (no copy through the
/// 2D path): that of a buffer a program made as a classic resource.
pub(crate) fn host_resource(gem: &Arc<Gem>) -> Option<u32> {
    classic_of(gem).map(|c| c.res)
}

/// A range of the host-visible region, given back once the host has let go
/// of it.
struct Range {
    three: Arc<ThreeD>,
    offset: u64,
    size: u64,
}

impl Drop for Range {
    fn drop(&mut self) {
        if let Some(r) = &self.three.region {
            r.release(self.offset, self.size);
        }
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        let host = &self.three.host;
        if self.mapped {
            host.send(Command::UnmapBlob { resource: self.res }, Vec::new(), None);
        }
        // The range is the host's until it has answered the last of these.
        let keep: Option<Arc<dyn Any + Send + Sync>> = self.offset.map(|offset| {
            Arc::new(Range {
                three: Arc::clone(&self.three),
                offset,
                size: self.size,
            }) as _
        });
        if self.created {
            host.send(Command::Unref { resource: self.res }, Vec::new(), keep);
        } else {
            drop(keep);
        }
        let _ = self.flags;
    }
}

/// The blob a buffer is.
fn blob_of(gem: &Arc<Gem>) -> Option<Arc<Blob>> {
    gem.tag()?.clone().downcast::<Blob>().ok()
}
