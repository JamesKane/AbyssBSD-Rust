// SPDX-License-Identifier: BSD-2-Clause
//! md(4) memory disks: `/dev/mdctl` attaches and detaches disks held in
//! kernel memory (`mdconfig -a -t malloc`) or backed by a regular file
//! (`mdconfig -a -t vnode -f FILE`), which `sys/storage` publishes as
//! `mdN` like any other disk, so devfs, `newfs`, and `mount` see them as
//! FreeBSD's.
//!
//! A vnode-backed disk holds its file open, for writing unless read-only
//! (`mdcreate_vnode`), and does its requests through the file's page
//! cache; reading past the file's end reads zeros.
//!
//! A disk's pages are allocated when first written; an unwritten page
//! reads as zeros, as FreeBSD's malloc disks do without `reserve`. Swap
//! disks are memory disks too, there being no swap, and a null disk
//! (`-t null`) keeps nothing: it reads zeros and drops what is written
//! (`mdstart_null`). Each disk has a
//! thread that does its requests, as FreeBSD's `md` worker does, so
//! completions never run under the disk class's locks.
//!
//! Behavior reference: sys/dev/md/md.c (`kern_mdattach_locked`,
//! `kern_mddetach_locked`, `kern_mdquery_locked`, `kern_mdresize_locked`,
//! `mdinit`, `mdcreate_malloc`, `mdcreate_swap`, `mdcreate_null`,
//! `g_md_dumpconf`).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::mem::offset_of;

use abi::errno::Errno;
use abi::md::{
    MD_ASYNC, MD_AUTOUNIT, MD_CACHE, MD_COMPRESS, MD_FORCE, MD_MALLOC, MD_MUSTDEALLOC, MD_NULL,
    MD_READONLY, MD_RESERVE, MD_SWAP, MD_VERIFY, MD_VNODE, MDIOCATTACH, MDIOCDETACH, MDIOCQUERY,
    MDIOCRESIZE, MDIOVERSION, MdIoctl,
};
use sched::{Sleepable, WaitQueue};
use storage::{Bio, BioError, BioOp, Disk, DiskInfo, DiskQueues};
use sync::SpinLock;
use vfs::CharDevice;

/// The disk name.
const NAME: &str = "md";
/// The sector size when `mdconfig` names none (`DEV_BSIZE`).
const DEFAULT_SECTOR: u32 = 512;
/// The largest transfer one request may make.
const MAX_TRANSFER: usize = 128 * 1024;
/// Memory is allocated in pages of this size.
const PAGE_BYTES: usize = 4096;
const PAGE: u64 = 4096;
/// The largest sector (`maxphys`).
const MAX_SECTOR: u32 = 1024 * 1024;

/// Requests waiting for a disk's thread, whether the disk is gone, and
/// the size a resize cut it to, if one did: its thread drops the pages
/// past that before it does anything else.
struct Queue {
    bios: SpinLock<(Vec<Bio>, bool, Option<u64>)>,
    wake: WaitQueue,
}

impl DiskQueues for Queue {
    fn queues(&self) -> usize {
        1
    }

    fn submit(&self, _: &Sleepable, _: usize, bios: &mut Vec<Bio>) {
        let mut q = self.bios.lock();
        if q.1 {
            drop(q);
            for bio in bios.drain(..) {
                bio.complete(Err(BioError::Gone));
            }
            return;
        }
        q.0.append(bios);
        drop(q);
        self.wake.wake_one();
    }
}

/// A disk's contents: the pages written so far.
struct Pages(BTreeMap<u64, Box<[u8]>>);

impl Pages {
    /// Drops what is at and after byte `size` (`vm_object_page_remove` in
    /// `mdresize`): a disk that grows again reads zeros there.
    fn cut(&mut self, size: u64) {
        let first = size.div_ceil(PAGE);
        self.0.split_off(&first);
        if !size.is_multiple_of(PAGE)
            && let Some(p) = self.0.get_mut(&(size / PAGE))
        {
            p[usize::try_from(size % PAGE).unwrap_or(0)..].fill(0);
        }
    }

    /// Copies `buf.len()` bytes at `offset` out of (`write` false) or into
    /// the disk.
    fn transfer(&mut self, offset: u64, buf: &mut [u8], write: bool) {
        let mut done = 0;
        while done < buf.len() {
            let at = offset + u64::try_from(done).unwrap_or(u64::MAX);
            let page = at / PAGE;
            let within = usize::try_from(at % PAGE).unwrap_or(0);
            let n = (buf.len() - done).min(PAGE_BYTES - within);
            let part = &mut buf[done..done + n];
            if write {
                let p = self
                    .0
                    .entry(page)
                    .or_insert_with(|| alloc::vec![0u8; PAGE_BYTES].into_boxed_slice());
                p[within..within + n].copy_from_slice(part);
            } else {
                match self.0.get(&page) {
                    Some(p) => part.copy_from_slice(&p[within..within + n]),
                    None => part.fill(0),
                }
            }
            done += n;
        }
    }
}

/// A vnode-backed disk's file (`s_vnode`), open while attached.
struct Backing {
    vnode: vfs::VnodeUse,
    /// Counted as a writer (opened `FWRITE`).
    writer: bool,
}

impl Drop for Backing {
    fn drop(&mut self) {
        if self.writer {
            self.vnode.drop_writer();
        }
    }
}

impl Backing {
    /// A request on the file (`mdstart_vnode`).
    fn transfer(
        &self,
        s: &Sleepable,
        offset: u64,
        buf: &mut [u8],
        write: bool,
    ) -> Result<(), BioError> {
        if write {
            let mut w = vfs::WriteBuf::new(buf);
            let n = self
                .vnode
                .write_at(s, offset, &mut w)
                .map_err(|_| BioError::Io)?;
            if n != buf.len() {
                return Err(BioError::Io);
            }
        } else {
            let mut r = vfs::ReadBuf::new(buf);
            self.vnode
                .read_at(s, offset, &mut r)
                .map_err(|_| BioError::Io)?;
            let n = r.filled().len();
            buf[n..].fill(0);
        }
        Ok(())
    }
}

/// A disk's thread: does its requests until the disk is detached.
fn worker(s: &Sleepable, q: &Queue, backing: Option<Backing>, null: bool) {
    let mut pages = Pages(BTreeMap::new());
    loop {
        q.wake.wait_until(s, || {
            let b = q.bios.lock();
            !b.0.is_empty() || b.1 || b.2.is_some()
        });
        let (batch, gone, cut) = {
            let mut b = q.bios.lock();
            (core::mem::take(&mut b.0), b.1, b.2.take())
        };
        if let Some(size) = cut {
            pages.cut(size);
        }
        for mut bio in batch {
            let r = if gone {
                Err(BioError::Gone)
            } else {
                // The buffer stays the request's own: a read's data goes
                // into the memory it brought (pages being filled), not
                // into a copy that would take its place.
                match (bio.op, &backing) {
                    (BioOp::Read, backing) => {
                        let mut data = alloc::vec![0; bio.buf.len()];
                        let r = match backing {
                            Some(b) => b.transfer(s, bio.offset, &mut data, false),
                            None if null => Ok(()),
                            None => {
                                pages.transfer(bio.offset, &mut data, false);
                                Ok(())
                            }
                        };
                        if r.is_ok() {
                            bio.buf.copy_from(&data);
                        }
                        r
                    }
                    (BioOp::Write, None) if null => Ok(()),
                    (BioOp::Write, backing) => {
                        // Lent pages are copied: memory to memory either way.
                        let mut data = bio.buf.to_vec();
                        match backing {
                            Some(b) => b.transfer(s, bio.offset, &mut data, true),
                            None => {
                                pages.transfer(bio.offset, &mut data, true);
                                Ok(())
                            }
                        }
                    }
                    (BioOp::Flush, Some(b)) => b.vnode.fsync(s).map_err(|_| BioError::Io),
                    (BioOp::Flush, None) => Ok(()),
                }
            };
            bio.complete(r);
        }
        if gone {
            return;
        }
    }
}

/// An attached disk.
struct Unit {
    disk: Arc<Disk>,
    queue: Arc<Queue>,
    kind: u32,
    options: u32,
    /// Firmware geometry `mdconfig -x` and `-y` gave (0 for none).
    fwsectors: u32,
    fwheads: u32,
    /// References to the disk with nothing using it (the disk lists' and
    /// devfs's); more means a mount holds it.
    idle_refs: usize,
    /// A vnode-backed disk's file: its path as given, and what `ident`
    /// shows (`MD-DEV<fsid>-INO<fileid>`).
    file: Option<(Vec<u8>, alloc::string::String)>,
}

static UNITS: SpinLock<BTreeMap<u32, Unit>> = SpinLock::new(BTreeMap::new());

/// `/dev/mdctl`.
struct Control;

fn get_u32(arg: &[u8], at: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&arg[at..at + 4]);
    u32::from_ne_bytes(b)
}

fn get_i64(arg: &[u8], at: usize) -> i64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&arg[at..at + 8]);
    i64::from_ne_bytes(b)
}

fn put(arg: &mut [u8], at: usize, v: &[u8]) {
    arg[at..at + v.len()].copy_from_slice(v);
}

/// `MDIOCATTACH`: a new disk; its unit is written back.
fn attach(s: &Sleepable, arg: &mut [u8]) -> Result<(), Errno> {
    let kind = get_u32(arg, offset_of!(MdIoctl, md_type));
    let mut options = get_u32(arg, offset_of!(MdIoctl, md_options));
    // `kern_mdattach_locked`: a type it knows; a preloaded disk is one
    // the loader made, and none can be attached (`EDOM`, as there).
    match kind {
        MD_MALLOC | MD_SWAP | MD_VNODE | MD_NULL => {}
        abi::md::MD_PRELOAD => return Err(Errno::EDOM),
        _ => return Err(Errno::EINVAL),
    }
    let given_sector = get_u32(arg, offset_of!(MdIoctl, md_sectorsize));
    let sector_size = match given_sector {
        0 => DEFAULT_SECTOR,
        n => n,
    };
    // No smaller than a sector (a negative size among them), whatever
    // the type.
    let size = get_i64(arg, offset_of!(MdIoctl, md_mediasize));
    if sector_size > MAX_SECTOR || size < i64::from(sector_size) {
        return Err(Errno::EINVAL);
    }
    let size = u64::try_from(size).map_err(|_| Errno::EINVAL)?;
    let (backing, file) = if kind == MD_VNODE {
        let (b, path, ident) = open_backing(s, arg, options)?;
        if !b.writer {
            options |= MD_READONLY;
        }
        // The options a vnode disk keeps (`sc->flags`).
        options &=
            MD_ASYNC | MD_CACHE | MD_FORCE | MD_VERIFY | MD_MUSTDEALLOC | MD_READONLY | MD_AUTOUNIT;
        (Some(b), Some((path, ident)))
    } else if kind == MD_MALLOC {
        // `mdcreate_malloc`.
        if options & !(MD_AUTOUNIT | MD_COMPRESS | MD_RESERVE) != 0
            || (given_sector != 0 && !given_sector.is_power_of_two())
        {
            return Err(Errno::EINVAL);
        }
        // Compression makes no sense with the space reserved.
        if options & MD_RESERVE != 0 {
            options &= !MD_COMPRESS;
        }
        options &= MD_COMPRESS | MD_FORCE | MD_RESERVE | MD_AUTOUNIT;
        (None, None)
    } else {
        // `mdcreate_swap`, `mdcreate_null`: whole pages.
        if !size.is_multiple_of(PAGE) {
            return Err(Errno::EDOM);
        }
        options &= if kind == MD_SWAP {
            MD_FORCE | MD_RESERVE | MD_AUTOUNIT
        } else {
            MD_AUTOUNIT
        };
        (None, None)
    };
    // `mdinit`: "truncating fractional last sector".
    let size = size - size % u64::from(sector_size);
    let unit = if options & MD_AUTOUNIT != 0 {
        storage::alloc_unit(NAME)
    } else {
        let u = get_u32(arg, offset_of!(MdIoctl, md_unit));
        if !storage::reserve_unit(NAME, u) {
            return Err(Errno::EBUSY);
        }
        u
    };
    let queue = Arc::new(Queue {
        bios: SpinLock::new((Vec::new(), false, None)),
        wake: WaitQueue::new(),
    });
    let q = Arc::clone(&queue);
    if sched::spawn("md", sched::Priority::KERNEL, move |s| {
        worker(s, &q, backing, kind == MD_NULL)
    })
    .is_err()
    {
        return Err(Errno::ENOMEM);
    }
    let info = DiskInfo {
        name: NAME,
        unit,
        sector_size,
        sectors: size / u64::from(sector_size),
        max_transfer: MAX_TRANSFER,
        read_only: options & MD_READONLY != 0,
    };
    // `int`s: a negative one is none.
    let geometry =
        |at| u32::try_from(i32::from_ne_bytes(get_u32(arg, at).to_ne_bytes())).unwrap_or(0);
    let (fwsectors, fwheads) = (
        geometry(offset_of!(MdIoctl, md_fwsectors)),
        geometry(offset_of!(MdIoctl, md_fwheads)),
    );
    let disk = storage::publish(s, info, Arc::clone(&queue) as Arc<dyn DiskQueues>);
    // One more for the table's own.
    let idle_refs = Arc::strong_count(&disk);
    UNITS.lock().insert(
        unit,
        Unit {
            disk,
            queue,
            kind,
            options: options & !MD_AUTOUNIT,
            fwsectors,
            fwheads,
            idle_refs,
            file,
        },
    );
    put(arg, offset_of!(MdIoctl, md_unit), &unit.to_ne_bytes());
    Ok(())
}

/// Opens the file a vnode-backed disk is attached to (`mdcreate_vnode`):
/// `md_file`'s path, for reading and, unless `MD_READONLY`, writing; a
/// regular file. Returns it, its path, and the disk's `ident`.
fn open_backing(
    s: &Sleepable,
    arg: &[u8],
    options: u32,
) -> Result<(Backing, Vec<u8>, alloc::string::String), Errno> {
    let at = offset_of!(MdIoctl, md_file);
    let ptr = u64::from_ne_bytes(arg[at..at + 8].try_into().map_err(|_| Errno::EINVAL)?);
    let path = crate::uaccess::copy_in_str_vec(ptr, abi::fcntl::PATH_MAX)?;
    let p = crate::proc::Process::current().ok_or(Errno::EINVAL)?;
    let v = crate::fs::lookup(s, &p, crate::fs::At::Cwd, &path, crate::fs::Walk::FOLLOW)?;
    let write = options & MD_READONLY == 0;
    let cred = crate::fs::cred(s);
    let mut want = vfs::ops::VREAD;
    if write {
        if v.is_dir() {
            return Err(Errno::EISDIR);
        }
        if v.mount().read_only() && v.kind() == vfs::Kind::Regular {
            return Err(Errno::EROFS);
        }
        want |= vfs::ops::VWRITE;
    }
    vfs::acl::access(s, &v, cred, want)?;
    if v.kind() != vfs::Kind::Regular {
        return Err(Errno::EINVAL);
    }
    if write {
        v.add_writer()?;
    }
    let backing = Backing {
        vnode: v.use_ref(),
        writer: write,
    };
    let st = v.stat(s)?;
    let ident = alloc::format!("MD-DEV{}-INO{}", st.st_dev, st.st_ino);
    Ok((backing, path, ident))
}

/// What GEOM's MD class shows of a memory disk (`g_md_dumpconf`).
#[derive(Clone, Debug)]
pub(crate) struct Info {
    pub(crate) unit: u32,
    /// `malloc`, `vnode`, or `swap`.
    pub(crate) kind: &'static str,
    /// A vnode-backed disk's file and `ident`.
    pub(crate) file: Option<(Vec<u8>, alloc::string::String)>,
    pub(crate) compress: bool,
    pub(crate) read_only: bool,
    pub(crate) fwsectors: u32,
    pub(crate) fwheads: u32,
}

/// The memory disk `disk` is, if it is one.
pub(crate) fn info(disk: &Arc<Disk>) -> Option<Info> {
    let units = UNITS.lock();
    let (&unit, u) = units.iter().find(|(_, u)| Arc::ptr_eq(&u.disk, disk))?;
    Some(Info {
        unit,
        kind: match u.kind {
            MD_SWAP => "swap",
            MD_VNODE => "vnode",
            MD_NULL => "null",
            _ => "malloc",
        },
        file: u.file.clone(),
        compress: u.options & MD_COMPRESS != 0,
        read_only: u.options & MD_READONLY != 0,
        fwsectors: u.fwsectors,
        fwheads: u.fwheads,
    })
}

/// `MDIOCDETACH`: `EBUSY` while mounted, unless forced.
fn detach(s: &Sleepable, arg: &[u8]) -> Result<(), Errno> {
    let unit = get_u32(arg, offset_of!(MdIoctl, md_unit));
    let options = get_u32(arg, offset_of!(MdIoctl, md_options));
    let (disk, idle_refs) = {
        let units = UNITS.lock();
        let u = units.get(&unit).ok_or(Errno::ENOENT)?;
        (Arc::clone(&u.disk), u.idle_refs)
    };
    // Open (`opencount`): references beyond the idle ones (this one, and
    // each partition's of its disk, among them), or an open or mount of
    // it or a partition.
    let parts = storage::partitions(&disk).len();
    let busy = Arc::strong_count(&disk) > idle_refs + 1 + parts || crate::geom_kern::in_use(&disk);
    drop(disk);
    if busy && options & MD_FORCE == 0 {
        return Err(Errno::EBUSY);
    }
    let u = UNITS.lock().remove(&unit).ok_or(Errno::ENOENT)?;
    storage::withdraw(s, &u.disk);
    u.queue.bios.lock().1 = true;
    u.queue.wake.wake_one();
    Ok(())
}

/// `MDIOCRESIZE` (`kern_mdresize_locked`, `mdresize`): a new size, cut
/// to whole sectors. Smaller needs `MD_FORCE`, on the disk or the
/// request; a swap disk's is whole pages, and a malloc disk has none
/// (`EOPNOTSUPP`).
fn resize(arg: &[u8]) -> Result<(), Errno> {
    let unit = get_u32(arg, offset_of!(MdIoctl, md_unit));
    let options = get_u32(arg, offset_of!(MdIoctl, md_options));
    if options & !(MD_FORCE | MD_RESERVE) != 0 {
        return Err(Errno::EINVAL);
    }
    let units = UNITS.lock();
    let u = units.get(&unit).ok_or(Errno::ENOENT)?;
    let sector = i64::from(u.disk.sector_size());
    let size = get_i64(arg, offset_of!(MdIoctl, md_mediasize));
    if size < sector {
        return Err(Errno::EINVAL);
    }
    let size = u64::try_from(size - size % sector).map_err(|_| Errno::EINVAL)?;
    if size < u.disk.bytes() && (u.options | options) & MD_FORCE == 0 {
        return Err(Errno::EBUSY);
    }
    match u.kind {
        MD_VNODE | MD_NULL => {}
        MD_SWAP => {
            if !size.is_multiple_of(PAGE) {
                return Err(Errno::EDOM);
            }
            if size < u.disk.bytes() {
                u.queue.bios.lock().2 = Some(size);
                u.queue.wake.wake_one();
            }
        }
        _ => return Err(Errno::EOPNOTSUPP),
    }
    storage::resize(&u.disk, size / u64::from(u.disk.sector_size()));
    Ok(())
}

/// `MDIOCQUERY`: a disk's type, options, and size.
fn query(arg: &mut [u8]) -> Result<(), Errno> {
    let unit = get_u32(arg, offset_of!(MdIoctl, md_unit));
    let units = UNITS.lock();
    let u = units.get(&unit).ok_or(Errno::ENOENT)?;
    let size = i64::try_from(u.disk.bytes()).unwrap_or(i64::MAX);
    put(arg, offset_of!(MdIoctl, md_type), &u.kind.to_ne_bytes());
    put(
        arg,
        offset_of!(MdIoctl, md_options),
        &u.options.to_ne_bytes(),
    );
    put(arg, offset_of!(MdIoctl, md_mediasize), &size.to_ne_bytes());
    put(
        arg,
        offset_of!(MdIoctl, md_sectorsize),
        &u.disk.sector_size().to_ne_bytes(),
    );
    // A vnode disk's file, to the caller's buffer (`kern_mdquery_locked`).
    if let Some((path, _)) = &u.file {
        let at = offset_of!(MdIoctl, md_file);
        let ptr = u64::from_ne_bytes(arg[at..at + 8].try_into().map_err(|_| Errno::EINVAL)?);
        if ptr != 0 {
            let mut out = path.clone();
            out.push(0);
            crate::uaccess::copy_out(ptr, &out)?;
        }
    }
    Ok(())
}

impl CharDevice for Control {
    fn ioctl(&self, s: &Sleepable, req: u32, arg: &mut [u8]) -> Result<(), Errno> {
        if !matches!(req, MDIOCATTACH | MDIOCDETACH | MDIOCQUERY | MDIOCRESIZE) {
            return Err(Errno::ENOTTY);
        }
        if arg.len() != size_of::<MdIoctl>() {
            return Err(Errno::EINVAL);
        }
        if get_u32(arg, offset_of!(MdIoctl, md_version)) != MDIOVERSION {
            return Err(Errno::EINVAL);
        }
        match req {
            MDIOCATTACH => attach(s, arg),
            MDIOCDETACH => detach(s, arg),
            MDIOCRESIZE => resize(arg),
            _ => query(arg),
        }
    }
}

/// Adds `/dev/mdctl` (FreeBSD's mode and owner).
pub(crate) fn init() {
    crate::fs::devfs::add(b"mdctl", 0o600, 0, 0, Arc::new(Control));
}
