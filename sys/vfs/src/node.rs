// SPDX-License-Identifier: BSD-2-Clause
//! What a file system implements for its files (docs/VFS.md §7): the
//! in-core node behind a vnode, with operations by kind.
//!
//! The node lives inside its vnode while the vnode exists: a file system
//! hands it over in [`FileSystem::load`](crate::FileSystem::load) and gets
//! it back in [`Node::reclaim`]. Operations that only look take `&self`
//! and run with the vnode locked shared; operations that change take
//! `&mut self`, under the exclusive lock. The generic layer has already
//! checked permissions, kinds, and names when it calls them.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;

use abi::dirent::{DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_REG, DT_SOCK};
use abi::errno::Errno;
use abi::stat::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFREG, S_IFSOCK};
use abi::time::Timespec;
use sched::Sleepable;

use crate::Uio;

/// What a vnode is. Fixed for its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Regular,
    Directory,
    Symlink,
    CharDevice,
    /// A block device node: FreeBSD's file systems keep them, though no
    /// device is opened through one.
    BlockDevice,
    Fifo,
    Socket,
}

impl Kind {
    /// The `S_IFMT` bits.
    #[must_use]
    pub const fn ifmt(self) -> u16 {
        match self {
            Self::Regular => S_IFREG,
            Self::Directory => S_IFDIR,
            Self::Symlink => S_IFLNK,
            Self::CharDevice => S_IFCHR,
            Self::BlockDevice => S_IFBLK,
            Self::Fifo => S_IFIFO,
            Self::Socket => S_IFSOCK,
        }
    }

    /// A directory entry's `d_type`.
    #[must_use]
    pub const fn dtype(self) -> u8 {
        match self {
            Self::Regular => DT_REG,
            Self::Directory => DT_DIR,
            Self::Symlink => DT_LNK,
            Self::CharDevice => DT_CHR,
            Self::BlockDevice => DT_BLK,
            Self::Fifo => DT_FIFO,
            Self::Socket => DT_SOCK,
        }
    }
}

/// A node's attributes (FreeBSD's `struct vattr`): what `stat` reports,
/// apart from the identity the vnode supplies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attr {
    /// Permission and set-id bits (`07777`).
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub size: u64,
    /// Bytes of storage the file uses (`st_blocks` is this over 512).
    pub bytes: u64,
    pub atime: Timespec,
    pub mtime: Timespec,
    pub ctime: Timespec,
    pub birthtime: Timespec,
    /// `chflags` flags.
    pub flags: u32,
    pub generation: u64,
    /// The device number, for device nodes.
    pub rdev: u64,
    /// The preferred I/O size; 0 for the mount's.
    pub blksize: u32,
    /// The number `stat` reports, when it is not the vnode's (0): a file
    /// system whose numbers can repeat, as msdosfs's FAT32 root shares
    /// FreeBSD's number with the first entry in it.
    pub fileid: u64,
    /// The type `stat` reports, when it is not the vnode's: fdescfs's
    /// `linrdlnk` entries say they are symbolic links (`va_type` `VLNK`)
    /// though lookups do not follow them (`VV_READLINK`).
    pub kind: Option<Kind>,
}

/// Changes to a node's attributes, each optional (FreeBSD's `VOP_SETATTR`
/// with `VNOVAL` for the rest). The file system updates `ctime` itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetAttr {
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// Truncate or extend (regular files only).
    pub size: Option<u64>,
    pub atime: Option<Timespec>,
    pub mtime: Option<Timespec>,
    pub birthtime: Option<Timespec>,
    pub flags: Option<u32>,
}

/// What a new directory entry names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewNode {
    Regular,
    Directory,
    Symlink(Vec<u8>),
    /// `mknod` of a character device: the number only (devfs serves the
    /// devices themselves).
    CharDevice(u64),
    /// `mknod` of a block device: the number only.
    BlockDevice(u64),
    Fifo,
    Socket,
}

impl NewNode {
    #[must_use]
    pub const fn kind(&self) -> Kind {
        match self {
            Self::Regular => Kind::Regular,
            Self::Directory => Kind::Directory,
            Self::Symlink(_) => Kind::Symlink,
            Self::CharDevice(_) => Kind::CharDevice,
            Self::BlockDevice(_) => Kind::BlockDevice,
            Self::Fifo => Kind::Fifo,
            Self::Socket => Kind::Socket,
        }
    }
}

/// Who creates a node, and with which permission bits (already masked by
/// the umask).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Create {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub time: Timespec,
}

/// One directory entry, as [`DirectoryNode::readdir`] reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry<'a> {
    pub name: &'a [u8],
    pub ino: u64,
    pub kind: Kind,
    /// Where reading resumes after this entry (its `d_off`).
    pub next: u64,
}

/// What an access check reads of a node (`vaccess`'s `file_mode`,
/// `file_uid`, `file_gid`, and the flags that forbid writing): a few
/// words, where [`Attr`] is the whole of `stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Perm {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub flags: u32,
}

impl From<&Attr> for Perm {
    fn from(a: &Attr) -> Self {
        Self {
            mode: a.mode,
            uid: a.uid,
            gid: a.gid,
            flags: a.flags,
        }
    }
}

/// Operations every node has.
pub trait Node: Send + Sync + Any {
    fn attr(&self, s: &Sleepable) -> Attr;

    /// What an access check reads ([`Perm`]): [`Self::attr`]'s, for a node
    /// that has nothing cheaper (an open asks on every call, as
    /// `VOP_ACCESS` reads the node's own fields).
    fn perm(&self, s: &Sleepable) -> Perm {
        Perm::from(&self.attr(s))
    }

    /// Applies `a`; the generic layer checked permissions and that a size
    /// change is for a regular file.
    fn setattr(&mut self, s: &Sleepable, a: &SetAttr) -> Result<(), Errno>;

    /// Writes the node's own metadata (its inode) and whatever else the
    /// file system keeps dirty for it; the file's pages went first.
    fn fsync(&mut self, _s: &Sleepable) -> Result<(), Errno> {
        Ok(())
    }

    /// Whether the last use going leaves [`Self::inactive`] work (FreeBSD's
    /// `VOP_NEED_INACTIVE`): asked with the vnode only shared, so most
    /// last closes take no exclusive lock.
    fn need_inactive(&self, _s: &Sleepable) -> bool {
        true
    }

    /// The last use of the vnode went: free the node's storage if it is
    /// unlinked (it is reclaimed next).
    fn inactive(&mut self, _s: &Sleepable) {}

    /// The vnode goes: hand the node back to the file system (or free it,
    /// if inactive freed it).
    fn reclaim(self: Box<Self>, s: &Sleepable);

    /// `FIOSEEKDATA` (`data`) or `FIOSEEKHOLE` on a regular file, from
    /// `offset`, which lies inside it: where the next data begins (`ENXIO`
    /// if only the end's hole is left), or the next hole (the file's size
    /// if it has none before its end). `None` from a file system that
    /// keeps no holes: the file is then all data.
    fn seek_extent(&self, _s: &Sleepable, _offset: u64, _data: bool) -> Result<Option<u64>, Errno> {
        Ok(None)
    }

    /// Extended attribute `name` in namespace `ns` (`VOP_GETEXTATTR`):
    /// `ENOATTR` if there is none, `EOPNOTSUPP` on a file system without
    /// them. The generic layer checked the caller and the name.
    fn get_extattr(&self, _s: &Sleepable, _ns: u8, _name: &[u8]) -> Result<Vec<u8>, Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    /// Sets extended attribute `name` to `value` (`VOP_SETEXTATTR`).
    fn set_extattr(
        &mut self,
        _s: &Sleepable,
        _ns: u8,
        _name: &[u8],
        _value: &[u8],
    ) -> Result<(), Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    /// Removes extended attribute `name` (`VOP_DELETEEXTATTR`).
    fn delete_extattr(&mut self, _s: &Sleepable, _ns: u8, _name: &[u8]) -> Result<(), Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    /// The names of the extended attributes in namespace `ns`
    /// (`VOP_LISTEXTATTR`), in the file system's order.
    fn list_extattr(&self, _s: &Sleepable, _ns: u8) -> Result<Vec<Vec<u8>>, Errno> {
        Err(Errno::EOPNOTSUPP)
    }

    /// The directory holding this node and its name there, when the file
    /// system knows them itself (FreeBSD's `VOP_VPTOCNP`): a layered file
    /// system answers from the layer below, whose name cache keeps them.
    /// `None` leaves the name cache and the directory's entries to tell.
    fn vptocnp(&self, _s: &Sleepable) -> Option<(u64, Vec<u8>)> {
        None
    }

    /// The vnode this one stacks on, for a layered file system (FreeBSD's
    /// `null_lowervp`): its advisory locks, writer and text counts, FIFO,
    /// and bound socket are that vnode's. Asked once, as the vnode is made.
    fn lower(&self) -> Option<Arc<crate::Vnode>> {
        None
    }

    /// Whether a UNIX-domain socket bound here is the lower vnode's
    /// (nullfs's `unixbypass`, its default); asked with [`Self::lower`].
    fn unp_bypass(&self) -> bool {
        true
    }

    /// What `readlink(2)` reads from a node that is not a symbolic link
    /// but answers it (FreeBSD's `VV_READLINK`: fdescfs's `linrdlnk`
    /// entries); `EINVAL` for the rest.
    fn read_link(&self, _s: &Sleepable) -> Result<Vec<u8>, Errno> {
        Err(Errno::EINVAL)
    }

    /// Whether the vnode goes as soon as its last use does, as nullfs's go
    /// on a mount without `cache` (`null_want_recycle`).
    fn recycle_when_unused(&self) -> bool {
        false
    }

    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// A regular file's contents.
pub trait RegularNode: Node {
    /// Reads from `offset` into `uio`; returns the bytes read (0 at or
    /// past the end).
    fn read(&self, s: &Sleepable, offset: u64, uio: &mut dyn Uio) -> Result<usize, Errno>;

    /// Writes `uio` at `offset`, extending the file; returns the bytes
    /// written.
    fn write(&mut self, s: &Sleepable, offset: u64, uio: &mut dyn Uio) -> Result<usize, Errno>;

    /// The whole contents, if they sit in memory for the kernel's
    /// lifetime (the memory disk's files): mapping them needs no I/O.
    fn resident(&self, _s: &Sleepable) -> Option<&'static [u8]> {
        None
    }

    /// The VM object holding the file's pages, which mappings share
    /// (FreeBSD's `v_object`), if the file system keeps one.
    fn object(&self, _s: &Sleepable) -> Option<Arc<vm::object::Object>> {
        None
    }
}

/// A node [`DirectoryNode::create`] made.
pub struct Made {
    pub ino: u64,
    /// The node, for its vnode (FreeBSD's `VOP_CREATE` returns the vnode).
    pub ops: Option<NodeOps>,
}

impl core::fmt::Debug for Made {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Made({}, node {})", self.ino, self.ops.is_some())
    }
}

impl From<u64> for Made {
    fn from(ino: u64) -> Self {
        Self { ino, ops: None }
    }
}

/// A directory.
pub trait DirectoryNode: Node {
    /// The inode named `name` (never `.` or `..`), or `ENOENT`.
    fn lookup(&self, s: &Sleepable, name: &[u8]) -> Result<u64, Errno>;

    /// A name [`DirectoryNode::lookup`] did not find, which the directory
    /// may make on the spot (devfs's `dev_clone`): `None` if it does not
    /// clone such names, else the node it made for this lookup or why it
    /// did not. Neither is cached, as each lookup may make another.
    fn lookup_clone(&self, s: &Sleepable, name: &[u8]) -> Option<Result<u64, Errno>> {
        let _ = (s, name);
        None
    }

    /// The inode of `..` (this directory's own at the file system's root).
    fn parent(&self, s: &Sleepable) -> u64;

    /// Makes a node and links it as `name`, which does not exist; returns
    /// its inode, and the node itself if the file system has it at hand
    /// (then it is not loaded again).
    fn create(
        &mut self,
        s: &Sleepable,
        name: &[u8],
        node: &NewNode,
        c: &Create,
    ) -> Result<Made, Errno>;

    /// Links the existing non-directory `target` (inode `ino`) as `name`,
    /// which does not exist.
    fn link(
        &mut self,
        s: &Sleepable,
        name: &[u8],
        ino: u64,
        target: &mut dyn Node,
    ) -> Result<(), Errno>;

    /// Removes the entry `name` for the non-directory `child`.
    fn remove(&mut self, s: &Sleepable, name: &[u8], child: &mut dyn Node) -> Result<(), Errno>;

    /// Removes the entry `name` for the directory `child`: `ENOTEMPTY`
    /// unless it holds only `.` and `..`.
    fn rmdir(
        &mut self,
        s: &Sleepable,
        name: &[u8],
        child: &mut dyn DirectoryNode,
    ) -> Result<(), Errno>;

    /// Calls `f` with each entry from cookie `from` on (0 is the start,
    /// with `.` and `..` first), in a stable order, until it returns
    /// `false` or the entries run out.
    fn readdir(
        &self,
        s: &Sleepable,
        from: u64,
        f: &mut dyn FnMut(DirEntry<'_>) -> bool,
    ) -> Result<(), Errno>;
}

/// A symbolic link.
pub trait SymlinkNode: Node {
    fn target(&self, s: &Sleepable) -> Result<Vec<u8>, Errno>;
}

/// `FIODTYPE`'s device kinds (FreeBSD's `D_DISK`, `D_TTY`).
pub const D_DISK: u32 = 0x0002;
pub const D_TTY: u32 = 0x0004;

/// A character device's operations, as devfs serves them.
pub trait CharDevice: Send + Sync {
    /// Called when the device is opened: `Some` opens that vnode instead
    /// (`/dev/tty` opens the caller's controlling terminal).
    fn open(&self) -> Result<Option<Arc<crate::Vnode>>, Errno> {
        Ok(None)
    }
    /// `/dev/fd/N` (`fdopen`): `Some(N)` makes an open of it share the
    /// caller's descriptor `N` instead (`dupfdopen`).
    fn dup_fd(&self) -> Option<i32> {
        None
    }
    /// Called when the device is opened, after [`CharDevice::open`]:
    /// `Some` serves this open file's I/O from that per-open device
    /// instead, which is dropped when the file closes (FreeBSD's
    /// `devfs_set_cdevpriv`, its destructor `Drop`).
    fn instance(&self, _s: &Sleepable) -> Result<Option<Arc<dyn CharDevice>>, Errno> {
        Ok(None)
    }
    /// [`CharDevice::instance`] for an open with `O_NONBLOCK` set or not
    /// (`d_open`'s `oflags`): a terminal waits for its carrier without.
    fn instance_nonblock(
        &self,
        s: &Sleepable,
        nonblock: bool,
    ) -> Result<Option<Arc<dyn CharDevice>>, Errno> {
        let _ = nonblock;
        self.instance(s)
    }
    /// [`CharDevice::instance_nonblock`] for an open for reading or not,
    /// and for writing or not (`d_open`'s `FREAD` and `FWRITE`): a disk
    /// counts its readers and writers, as GEOM's DEV class does; a write-only
    /// `/dev/bpf` taps nothing.
    fn instance_open(
        &self,
        s: &Sleepable,
        nonblock: bool,
        read: bool,
        write: bool,
    ) -> Result<Option<Arc<dyn CharDevice>>, Errno> {
        let _ = (read, write);
        self.instance_nonblock(s, nonblock)
    }
    /// Reads into `uio` from `offset` (the file's offset, which disks use
    /// and terminals ignore); `nonblock` asks for `EAGAIN` instead of
    /// waiting. A device with no `d_read` fails `ENODEV` (`no_read`).
    fn read(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        offset: u64,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        let _ = (s, uio, offset, nonblock);
        Err(Errno::ENODEV)
    }
    /// Writes from `uio` at `offset`; no `d_write` fails `ENODEV`
    /// (`no_write`).
    fn write(
        &self,
        s: &Sleepable,
        uio: &mut dyn Uio,
        offset: u64,
        nonblock: bool,
    ) -> Result<usize, Errno> {
        let _ = (s, uio, offset, nonblock);
        Err(Errno::ENODEV)
    }
    /// Whether mapping it gives zero-filled anonymous memory, as
    /// `/dev/zero` does (`D_MMAP_ANON`).
    fn maps_as_zeros(&self) -> bool {
        false
    }
    /// Its memory for a shared mapping of `pages` pages from page `page`
    /// (`d_mmap`, through the device pager): the object, which the
    /// mapping reaches from `page` on.
    ///
    /// # Errors
    ///
    /// `ENODEV` if it cannot be mapped; `EINVAL` for pages it hasn't.
    fn mmap(&self, page: u64, pages: u64) -> Result<Arc<vm::object::Object>, Errno> {
        let _ = (page, pages);
        Err(Errno::ENODEV)
    }
    /// Its kind, as `FIODTYPE` reports it (FreeBSD's `d_flags &
    /// D_TYPEMASK`): [`D_DISK`], [`D_TTY`], or 0.
    fn dtype(&self) -> u32 {
        0
    }
    /// Device-specific control: `arg` is the request's argument, already
    /// copied in and copied back out afterwards.
    fn ioctl(&self, _s: &Sleepable, _req: u32, _arg: &mut [u8]) -> Result<(), Errno> {
        Err(Errno::ENOTTY)
    }
    /// [`CharDevice::ioctl`], with the value the call returns (FreeBSD's
    /// `td_retval[0]`): 0 unless a device's requests say otherwise.
    fn ioctl_value(&self, s: &Sleepable, req: u32, arg: &mut [u8]) -> Result<usize, Errno> {
        self.ioctl(s, req, arg).map(|()| 0)
    }
    /// [`CharDevice::ioctl_value`] for an open file with flags `fflag`
    /// (`FREAD`, `FWRITE`, ...: `d_ioctl`'s `fflag`), which some requests
    /// check.
    fn ioctl_file(
        &self,
        s: &Sleepable,
        req: u32,
        arg: &mut [u8],
        fflag: u32,
    ) -> Result<usize, Errno> {
        let _ = fflag;
        self.ioctl_value(s, req, arg)
    }
    /// The open file's `O_ASYNC` was set or cleared (`FIOASYNC`,
    /// `fcntl(F_SETFL)`): FreeBSD's `FIOASYNC` reaching `d_ioctl`, for a
    /// device that sends `SIGIO`.
    fn set_async(&self, on: bool) {
        let _ = on;
    }
    /// The node is being revoked (`revoke(2)`, a session's end): every
    /// open of it is over, as if each had closed, though their files stay
    /// open, dead. Devices that count their opens forget them here.
    fn revoke(&self, s: &Sleepable) {
        let _ = s;
    }
    /// The `poll` events of `events` that hold now (`d_poll`); with a
    /// poller, registered on the device's [`event::Notify`] first when
    /// none does. A device without one is always readable and writable
    /// (`no_poll`).
    fn poll(&self, events: i16, w: Option<&Arc<dyn event::Wake>>) -> i16 {
        let _ = w;
        poll_no_poll(events)
    }
    /// The filter for a knote on the device (`d_kqfilter`): `ENODEV`
    /// unless it has one (`no_kqfilter`).
    ///
    /// # Errors
    ///
    /// What `kevent` reports for the change.
    fn kqfilter(
        &self,
        kev: &abi::event::Kevent,
    ) -> Result<alloc::boxed::Box<dyn event::Filter>, Errno> {
        let _ = kev;
        Err(Errno::ENODEV)
    }
}

/// `poll` on an object that cannot wait (`poll_no_poll`): readable and
/// writable, and `POLLNVAL` for anything beyond the standard events.
#[must_use]
pub fn poll_no_poll(events: i16) -> i16 {
    use abi::event::{POLLIN, POLLNVAL, POLLOUT, POLLRDNORM, POLLSTANDARD, POLLWRNORM};
    if events & !POLLSTANDARD != 0 {
        return POLLNVAL;
    }
    events & (POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM)
}

/// A device: its number and the driver behind it.
#[derive(Clone)]
pub struct Device {
    pub rdev: u64,
    pub ops: Arc<dyn CharDevice>,
}

impl core::fmt::Debug for Device {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Device({:#x})", self.rdev)
    }
}

/// A device node: devfs's, whose opens reach the device.
pub trait DeviceNode: Node {
    /// The device: `ENXIO` for a node that reaches none (a layer over a
    /// device node outside devfs).
    fn device(&self, s: &Sleepable) -> Result<Device, Errno>;
}

/// A node, by kind.
pub enum NodeOps {
    Regular(Box<dyn RegularNode>),
    Directory(Box<dyn DirectoryNode>),
    Symlink(Box<dyn SymlinkNode>),
    /// A character device served by devfs.
    Device(Box<dyn DeviceNode>),
    /// A node with no operations of its own: a FIFO, a socket, or a device
    /// node outside devfs (which, as on FreeBSD, cannot be opened).
    Other(Kind, Box<dyn Node>),
}

impl NodeOps {
    #[must_use]
    pub fn kind(&self) -> Kind {
        match self {
            Self::Regular(_) => Kind::Regular,
            Self::Directory(_) => Kind::Directory,
            Self::Symlink(_) => Kind::Symlink,
            Self::Device(_) => Kind::CharDevice,
            Self::Other(k, _) => *k,
        }
    }

    /// The operations every node has.
    #[must_use]
    pub fn node(&self) -> &dyn Node {
        match self {
            Self::Regular(n) => &**n,
            Self::Directory(n) => &**n,
            Self::Symlink(n) => &**n,
            Self::Device(n) => &**n,
            Self::Other(_, n) => &**n,
        }
    }

    pub fn node_mut(&mut self) -> &mut dyn Node {
        match self {
            Self::Regular(n) => &mut **n,
            Self::Directory(n) => &mut **n,
            Self::Symlink(n) => &mut **n,
            Self::Device(n) => &mut **n,
            Self::Other(_, n) => &mut **n,
        }
    }

    /// Hands the node back to its file system.
    pub fn reclaim(self, s: &Sleepable) {
        match self {
            Self::Regular(n) => n.reclaim(s),
            Self::Directory(n) => n.reclaim(s),
            Self::Symlink(n) => n.reclaim(s),
            Self::Device(n) => n.reclaim(s),
            Self::Other(_, n) => n.reclaim(s),
        }
    }
}

impl core::fmt::Debug for NodeOps {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "NodeOps({:?})", self.kind())
    }
}
