// SPDX-License-Identifier: BSD-2-Clause
//! tmpfs (docs/VFS.md §10.2): a file system in memory.
//!
//! Every node lives in the file system's table while no vnode holds it,
//! and inside its vnode while one does (handed over by `load`, back by
//! `reclaim`). Directories map names to inodes; each entry gets a cookie
//! when it is made, so `getdirentries` resumes where it left off however
//! the directory changes meanwhile (0 is `.`, 1 is `..`, as FreeBSD's
//! tmpfs numbers them). A file's data is an anonymous VM object, read and
//! written through the page cache and mapped as it is (FreeBSD's tmpfs
//! uses a swap object): a page never written is a hole that reads as
//! zeros.
//!
//! Behavior reference: sys/fs/tmpfs.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicI64, AtomicU8, Ordering};

use abi::errno::Errno;
use abi::time::Timespec;
use intmap::IntMap;
use sched::Sleepable;
use sync::PreemptLock;

use crate::mount::{FileSystem, FsStats, Rename};
use crate::node::{
    Attr, Create, DirEntry, DirectoryNode, Kind, Made, NewNode, Node, NodeOps, RegularNode,
    SetAttr, SymlinkNode,
};
use crate::{Uio, now, pagecache};

/// The root directory's inode, as FreeBSD's tmpfs numbers it.
pub const ROOT_INO: u64 = 2;

/// The most links a node may have (FreeBSD's tmpfs: `TMPFS_LINK_MAX`).
const LINK_MAX: u64 = i32::MAX as u64;

/// What a node holds.
enum Data {
    /// The data's pages, and the size.
    Regular(Arc<vm::object::Object>, u64),
    Directory(Dir),
    Symlink(Vec<u8>),
    /// A FIFO, a socket, or a device node.
    Other,
}

struct Dir {
    parent: u64,
    /// A name's hash to the cookies of the entries with that hash (one,
    /// nearly always): a lookup compares numbers, then one name (FreeBSD's
    /// tmpfs keys its entries by a name's hash too). Hashed, so a lookup
    /// probes a slot or two rather than walking a tree.
    names: IntMap<u64, Cookies>,
    /// Cookie to the entry.
    entries: IntMap<u64, (Box<[u8]>, u64, Kind)>,
    /// The cookies in creation order, for `readdir` to resume from one.
    order: BTreeSet<u64>,
    next_cookie: u64,
}

/// The entries whose names share a hash.
enum Cookies {
    One(u64),
    More(Vec<u64>),
}

impl Cookies {
    fn as_slice(&self) -> &[u64] {
        match self {
            Self::One(c) => core::slice::from_ref(c),
            Self::More(v) => v,
        }
    }
}

impl Dir {
    fn new(parent: u64) -> Self {
        Self {
            parent,
            names: IntMap::new(),
            entries: IntMap::new(),
            order: BTreeSet::new(),
            next_cookie: 2,
        }
    }

    /// The cookie of entry `name`.
    fn cookie(&self, h: u64, name: &[u8]) -> Option<u64> {
        self.names
            .get(&h)?
            .as_slice()
            .iter()
            .copied()
            .find(|c| self.entries.get(c).is_some_and(|(n, ..)| **n == *name))
    }

    fn get(&self, name: &[u8]) -> Option<(u64, Kind)> {
        let c = self.cookie(hash(name), name)?;
        self.entries.get(&c).map(|(_, ino, k)| (*ino, *k))
    }

    fn insert(&mut self, name: &[u8], ino: u64, kind: Kind) {
        let c = self.next_cookie;
        self.next_cookie += 1;
        self.entries.insert(c, (name.into(), ino, kind));
        self.order.insert(c);
        let h = hash(name);
        match self.names.get_mut(&h) {
            None => {
                self.names.insert(h, Cookies::One(c));
            }
            Some(e) => {
                let more = match e {
                    Cookies::One(o) => alloc::vec![*o, c],
                    Cookies::More(v) => [v.as_slice(), &[c]].concat(),
                };
                *e = Cookies::More(more);
            }
        }
    }

    fn remove(&mut self, name: &[u8]) -> Option<u64> {
        let h = hash(name);
        let c = self.cookie(h, name)?;
        if let Some(e) = self.names.get_mut(&h) {
            let rest: Vec<u64> = e.as_slice().iter().copied().filter(|x| *x != c).collect();
            match rest.as_slice() {
                [] => {
                    self.names.remove(&h);
                }
                [one] => *e = Cookies::One(*one),
                _ => *e = Cookies::More(rest),
            }
        }
        self.order.remove(&c);
        self.entries.remove(&c).map(|(_, ino, _)| ino)
    }
}

/// A name's hash, for [`Dir`].
fn hash(name: &[u8]) -> u64 {
    crate::cache::hash_name(0, name)
}

/// One file.
struct TmpNode {
    ino: u64,
    kind: Kind,
    attr: Attr,
    data: Data,
    fs: Arc<Shared>,
    /// Freed by `inactive` (unlinked): `reclaim` drops it.
    freed: bool,
    /// A write's times, stamped when first asked for (FreeBSD's
    /// `TMPFS_NODE_MODIFIED`, settled by `tmpfs_itimes`), so a write
    /// reads no clock.
    pending: Pending,
    /// A read's access time, the same way (`tn_accessed`, which
    /// `tmpfs_set_accessed` sets under the vnode's shared lock).
    accessed: Pending,
    /// Extended attributes, newest first (`tn_extattrs`): namespace, name,
    /// value.
    extattrs: Vec<(u8, Vec<u8>, Vec<u8>)>,
}

/// A write's modification and change times, not yet in a node's `attr`:
/// due (no clock read yet), then stamped once, which readers under the
/// vnode's shared lock then read with no lock. Writers hold the vnode
/// exclusively, so they change it with plain stores.
struct Pending {
    state: AtomicU8,
    sec: AtomicI64,
    nsec: AtomicI64,
    /// Taken only to stamp, so that readers agree on one time.
    stamping: PreemptLock<()>,
}

const NONE: u8 = 0;
const DUE: u8 = 1;
const STAMPED: u8 = 2;

impl Pending {
    const fn new() -> Self {
        Self {
            state: AtomicU8::new(NONE),
            sec: AtomicI64::new(0),
            nsec: AtomicI64::new(0),
            stamping: PreemptLock::new(()),
        }
    }

    /// Makes the time due, from under the vnode's shared lock: a time
    /// already stamped (one a `stat` has seen) is due again, later.
    fn set_due(&self) {
        if self.state.load(Ordering::Acquire) != DUE {
            let _stamping = self.stamping.lock();
            self.state.store(DUE, Ordering::Release);
        }
    }

    /// The pending times, stamping them if due; `None` if there are none.
    fn get(&self) -> Option<Timespec> {
        let mut state = self.state.load(Ordering::Acquire);
        if state == DUE {
            let _stamping = self.stamping.lock();
            state = self.state.load(Ordering::Acquire);
            if state == DUE {
                let t = now();
                self.sec.store(t.tv_sec, Ordering::Relaxed);
                self.nsec.store(t.tv_nsec, Ordering::Relaxed);
                self.state.store(STAMPED, Ordering::Release);
                return Some(t);
            }
        }
        (state == STAMPED).then(|| Timespec {
            tv_sec: self.sec.load(Ordering::Relaxed),
            tv_nsec: self.nsec.load(Ordering::Relaxed),
        })
    }
}

/// The state every node of one mount shares.
struct Shared {
    /// Where file pages come from.
    pages: &'static dyn vm::object::PageOps,
    /// Nodes no vnode holds.
    nodes: PreemptLock<BTreeMap<u64, Box<TmpNode>>>,
    next_ino: PreemptLock<u64>,
    /// Pages of file data and nodes in use (`tm_pages_used`,
    /// `tm_nodes_inuse`).
    usage: PreemptLock<(u64, u64)>,
    /// The most pages the mount may use, its nodes' among them
    /// (`tm_pages_max`, from the `size` option); `u64::MAX` for no limit.
    max_pages: u64,
}

/// What a node takes of the mount's size, about FreeBSD's
/// `sizeof(struct tmpfs_node) + sizeof(struct tmpfs_dirent)`.
const NODE_BYTES: u64 = 296;

impl Shared {
    /// `tmpfs_pages_used`: the files' pages and the nodes'.
    fn pages_used(&self) -> u64 {
        let (pages, nodes) = *self.usage.lock();
        pages + (nodes * NODE_BYTES).div_ceil(4096)
    }

    /// `tmpfs_pages_check_avail`: whether a file may grow from `old` to
    /// `new` bytes.
    fn may_grow(&self, new: u64, old: u64) -> Result<(), Errno> {
        if self.max_pages == u64::MAX {
            return Ok(());
        }
        let more = new.div_ceil(4096).saturating_sub(old.div_ceil(4096));
        if more > 0 && self.pages_used().saturating_add(more) > self.max_pages {
            return Err(Errno::ENOSPC);
        }
        Ok(())
    }
}

/// A mounted tmpfs.
pub struct TmpFs {
    shared: Arc<Shared>,
}

impl core::fmt::Debug for TmpFs {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (pages, nodes) = *self.shared.usage.lock();
        write!(f, "TmpFs({nodes} nodes, {pages} pages)")
    }
}

impl TmpFs {
    /// An empty tmpfs whose root has permissions `mode`, owned by `uid`
    /// and `gid`, whose files' pages come from `pages`.
    #[must_use]
    pub fn new(mode: u16, uid: u32, gid: u32, pages: &'static dyn vm::object::PageOps) -> Self {
        Self::with_size(mode, uid, gid, pages, 0)
    }

    /// The same, holding no more than `size` bytes (`mount -o size=`),
    /// rounded up to whole pages; 0 is no limit (`tmpfs_mount`).
    #[must_use]
    pub fn with_size(
        mode: u16,
        uid: u32,
        gid: u32,
        pages: &'static dyn vm::object::PageOps,
        size: u64,
    ) -> Self {
        let max_pages = match size {
            0 => u64::MAX,
            n => n.div_ceil(4096),
        };
        let shared = Arc::new(Shared {
            max_pages,
            pages,
            nodes: PreemptLock::new(BTreeMap::new()),
            next_ino: PreemptLock::new(ROOT_INO + 1),
            usage: PreemptLock::new((0, 1)),
        });
        let t = now();
        let root = Box::new(TmpNode {
            extattrs: Vec::new(),
            ino: ROOT_INO,
            kind: Kind::Directory,
            attr: Attr {
                mode,
                uid,
                gid,
                nlink: 2,
                atime: t,
                mtime: t,
                ctime: t,
                birthtime: t,
                ..Attr::default()
            },
            data: Data::Directory(Dir::new(ROOT_INO)),
            fs: Arc::clone(&shared),
            freed: false,
            pending: Pending::new(),
            accessed: Pending::new(),
        });
        shared.nodes.lock().insert(ROOT_INO, root);
        Self { shared }
    }
}

fn downcast(n: &mut dyn Node) -> Result<&mut TmpNode, Errno> {
    n.as_any_mut().downcast_mut::<TmpNode>().ok_or(Errno::EXDEV)
}

fn dir_mut(n: &mut TmpNode) -> Result<&mut Dir, Errno> {
    match &mut n.data {
        Data::Directory(d) => Ok(d),
        _ => Err(Errno::ENOTDIR),
    }
}

impl TmpNode {
    fn dir(&self) -> Result<&Dir, Errno> {
        match &self.data {
            Data::Directory(d) => Ok(d),
            _ => Err(Errno::ENOTDIR),
        }
    }

    /// A write's pending times go into `attr`, before anything else sets
    /// them.
    fn settle(&mut self) {
        if let Some(t) = self.pending.get() {
            self.attr.mtime = t;
            self.attr.ctime = t;
            *self.pending.state.get_mut() = NONE;
        }
        if let Some(t) = self.accessed.get() {
            self.attr.atime = t;
            *self.accessed.state.get_mut() = NONE;
        }
    }

    /// The directory's contents changed.
    fn touch_dir(&mut self) {
        let t = now();
        self.attr.mtime = t;
        self.attr.ctime = t;
    }
}

impl Node for TmpNode {
    /// `tmpfs_seek_data`, `tmpfs_seek_hole`: a page the file's object
    /// holds is data, one it never got is a hole.
    fn seek_extent(&self, _s: &Sleepable, offset: u64, data: bool) -> Result<Option<u64>, Errno> {
        let Data::Regular(object, size) = &self.data else {
            return Ok(None);
        };
        let end = size.div_ceil(4096);
        let mut at = offset / 4096;
        // A piece at a time: the object's lock is not held for the whole
        // of a large file.
        while at < end {
            let stop = end.min(at + 1024);
            if let Some(i) = object.next_held(at, stop, data) {
                return Ok(Some((i * 4096).max(offset)));
            }
            at = stop;
        }
        if data {
            Err(Errno::ENXIO)
        } else {
            Ok(Some(*size))
        }
    }

    fn get_extattr(&self, _s: &Sleepable, ns: u8, name: &[u8]) -> Result<Vec<u8>, Errno> {
        self.extattrs
            .iter()
            .find(|(n, k, _)| *n == ns && k == name)
            .map(|(_, _, v)| v.clone())
            .ok_or(Errno::ENOATTR)
    }

    fn set_extattr(
        &mut self,
        _s: &Sleepable,
        ns: u8,
        name: &[u8],
        value: &[u8],
    ) -> Result<(), Errno> {
        self.extattrs.retain(|(n, k, _)| !(*n == ns && k == name));
        self.extattrs.insert(0, (ns, name.to_vec(), value.to_vec()));
        Ok(())
    }

    fn delete_extattr(&mut self, _s: &Sleepable, ns: u8, name: &[u8]) -> Result<(), Errno> {
        let before = self.extattrs.len();
        self.extattrs.retain(|(n, k, _)| !(*n == ns && k == name));
        if self.extattrs.len() == before {
            return Err(Errno::ENOATTR);
        }
        Ok(())
    }

    fn list_extattr(&self, _s: &Sleepable, ns: u8) -> Result<Vec<Vec<u8>>, Errno> {
        Ok(self
            .extattrs
            .iter()
            .filter(|(n, _, _)| *n == ns)
            .map(|(_, k, _)| k.clone())
            .collect())
    }

    fn attr(&self, _s: &Sleepable) -> Attr {
        let mut a = self.attr;
        if let Some(t) = self.pending.get() {
            a.mtime = t;
            a.ctime = t;
        }
        if let Some(t) = self.accessed.get() {
            a.atime = t;
        }
        a.size = match &self.data {
            Data::Regular(_, size) => *size,
            Data::Symlink(v) => v.len() as u64,
            // FreeBSD's tmpfs: a fixed size per entry.
            Data::Directory(d) => (d.entries.len() as u64 + 2) * 32,
            Data::Other => 0,
        };
        a.bytes = a.size.next_multiple_of(4096);
        a
    }

    fn perm(&self, _s: &Sleepable) -> crate::node::Perm {
        crate::node::Perm::from(&self.attr)
    }

    fn setattr(&mut self, s: &Sleepable, a: &SetAttr) -> Result<(), Errno> {
        self.settle();
        let t = now();
        if let Some(size) = a.size {
            let Data::Regular(object, cur) = &mut self.data else {
                return Err(Errno::EINVAL);
            };
            if i64::try_from(size).is_err() {
                return Err(Errno::EFBIG);
            }
            // `tmpfs_reg_resize`.
            self.fs.may_grow(size, *cur)?;
            resize(s, object, *cur, size);
            usage(&self.fs, size, *cur);
            *cur = size;
            self.attr.mtime = t;
        }
        if let Some(m) = a.mode {
            self.attr.mode = m & 0o7777;
        }
        if let Some(u) = a.uid {
            self.attr.uid = u;
        }
        if let Some(g) = a.gid {
            self.attr.gid = g;
        }
        if let Some(x) = a.atime {
            self.attr.atime = x;
        }
        if let Some(x) = a.mtime {
            self.attr.mtime = x;
        }
        if let Some(x) = a.birthtime {
            self.attr.birthtime = x;
        }
        if let Some(f) = a.flags {
            self.attr.flags = f;
        }
        self.attr.ctime = t;
        Ok(())
    }

    fn need_inactive(&self, _s: &Sleepable) -> bool {
        self.attr.nlink == 0 && !self.freed
    }

    fn inactive(&mut self, _s: &Sleepable) {
        if self.attr.nlink == 0 && !self.freed {
            let bytes = match &self.data {
                Data::Regular(_, size) => *size,
                Data::Symlink(v) => v.len() as u64,
                _ => 0,
            };
            usage(&self.fs, 0, bytes);
            self.fs.usage.lock().1 -= 1;
            self.data = Data::Other;
            self.freed = true;
        }
    }

    fn reclaim(self: Box<Self>, _s: &Sleepable) {
        if !self.freed {
            let fs = Arc::clone(&self.fs);
            fs.nodes.lock().insert(self.ino, self);
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The file's object, from `old` bytes to `new`: it ends where the file
/// does (`tmpfs_reg_resize` sets the object's size), so a mapping past the
/// end gets `SIGBUS`. A new end is set before what is past it goes, and a
/// longer one only once the old last page's tail is zeros.
fn resize(s: &Sleepable, object: &Arc<vm::object::Object>, old: u64, new: u64) {
    let end = new.div_ceil(4096);
    if new < old {
        object.set_limit(end);
    }
    pagecache::resize(s, object, old, new);
    object.set_limit(end);
}

/// Moves the usage count from a file of `old` bytes to one of `new`: in
/// pages, as `tmpfs_reg_resize` counts.
fn usage(fs: &Shared, new: u64, old: u64) {
    let mut u = fs.usage.lock();
    u.0 = u.0.saturating_sub(old.div_ceil(4096)) + new.div_ceil(4096);
}

impl RegularNode for TmpNode {
    fn read(&self, s: &Sleepable, offset: u64, uio: &mut dyn Uio) -> Result<usize, Errno> {
        let Data::Regular(object, size) = &self.data else {
            return Err(Errno::EINVAL);
        };
        // `tmpfs_read`'s `tmpfs_set_accessed`.
        self.accessed.set_due();
        pagecache::read(s, object, *size, offset, uio)
    }

    fn write(&mut self, s: &Sleepable, offset: u64, uio: &mut dyn Uio) -> Result<usize, Errno> {
        let Data::Regular(object, size) = &mut self.data else {
            return Err(Errno::EINVAL);
        };
        let end = offset.checked_add(uio.resid() as u64).ok_or(Errno::EFBIG)?;
        if i64::try_from(end).is_err() {
            return Err(Errno::EFBIG);
        }
        // `tmpfs_write` grows the file first (`tmpfs_reg_resize`), and
        // writes nothing of what does not fit the mount.
        if end > *size {
            self.fs.may_grow(end, *size)?;
        }
        // Past the end: what lies between reads as zeros (resize zeroes
        // the rest of the old last page).
        if end > *size {
            resize(s, object, *size, end);
        }
        let n = pagecache::write(s, object, offset, uio);
        // A write that failed leaves the file's size as it was.
        let new = match n {
            Ok(wrote) => (*size).max(offset + wrote as u64),
            Err(_) => *size,
        };
        // What the write did not reach is not the file's.
        if end > new {
            resize(s, object, end, new);
        }
        let n = n?;
        // The mount's count moves only when the file grows (`tmpfs_write`
        // accounts in `tmpfs_reg_resize` alone).
        if new != *size {
            usage(&self.fs, new, *size);
        }
        *size = new;
        // Under the vnode's exclusive lock: no reader is looking.
        // (`tmpfs_write` marks it accessed too.)
        *self.pending.state.get_mut() = DUE;
        *self.accessed.state.get_mut() = DUE;
        Ok(n)
    }

    fn object(&self, _s: &Sleepable) -> Option<Arc<vm::object::Object>> {
        match &self.data {
            Data::Regular(o, _) => Some(Arc::clone(o)),
            _ => None,
        }
    }
}

impl SymlinkNode for TmpNode {
    fn target(&self, _s: &Sleepable) -> Result<Vec<u8>, Errno> {
        match &self.data {
            Data::Symlink(t) => Ok(t.clone()),
            _ => Err(Errno::EINVAL),
        }
    }
}

impl DirectoryNode for TmpNode {
    fn lookup(&self, _s: &Sleepable, name: &[u8]) -> Result<u64, Errno> {
        self.dir()?
            .get(name)
            .map(|(ino, _)| ino)
            .ok_or(Errno::ENOENT)
    }

    fn parent(&self, _s: &Sleepable) -> u64 {
        self.dir().map_or(self.ino, |d| d.parent)
    }

    fn create(
        &mut self,
        _s: &Sleepable,
        name: &[u8],
        node: &NewNode,
        c: &Create,
    ) -> Result<Made, Errno> {
        let kind = node.kind();
        if kind == Kind::Directory && self.attr.nlink >= LINK_MAX {
            return Err(Errno::EMLINK);
        }
        let ino = {
            let mut n = self.fs.next_ino.lock();
            let ino = *n;
            *n += 1;
            ino
        };
        let (data, nlink, rdev) = match node {
            NewNode::Regular => {
                // The file holds its object, so no mapping is ever its
                // only one: unmapping must not free the file's pages
                // (FreeBSD clears `OBJ_ONEMAPPING` on tmpfs objects).
                let object = vm::object::Object::process_anonymous(self.fs.pages);
                // Empty: it ends where it starts.
                object.set_limit(0);
                object.set_shared();
                (Data::Regular(object, 0), 1, 0)
            }
            NewNode::Directory => (Data::Directory(Dir::new(self.ino)), 2, 0),
            NewNode::Symlink(t) => (Data::Symlink(t.clone()), 1, 0),
            NewNode::CharDevice(rdev) | NewNode::BlockDevice(rdev) => (Data::Other, 1, *rdev),
            NewNode::Fifo | NewNode::Socket => (Data::Other, 1, 0),
        };
        let bytes = match &data {
            Data::Symlink(t) => t.len() as u64,
            _ => 0,
        };
        let new = Box::new(TmpNode {
            extattrs: Vec::new(),
            ino,
            kind,
            attr: Attr {
                mode: c.mode & 0o7777,
                uid: c.uid,
                gid: c.gid,
                nlink,
                atime: c.time,
                mtime: c.time,
                ctime: c.time,
                birthtime: c.time,
                generation: 1,
                rdev,
                ..Attr::default()
            },
            data,
            fs: Arc::clone(&self.fs),
            freed: false,
            pending: Pending::new(),
            accessed: Pending::new(),
        });
        {
            let mut u = self.fs.usage.lock();
            u.0 += bytes.div_ceil(4096);
            u.1 += 1;
        }
        dir_mut(self)?.insert(name, ino, kind);
        if kind == Kind::Directory {
            self.attr.nlink += 1;
        }
        self.touch_dir();
        Ok(Made {
            ino,
            ops: Some(ops_of(new)),
        })
    }

    fn link(
        &mut self,
        _s: &Sleepable,
        name: &[u8],
        ino: u64,
        target: &mut dyn Node,
    ) -> Result<(), Errno> {
        let t = downcast(target)?;
        if t.attr.nlink >= LINK_MAX {
            return Err(Errno::EMLINK);
        }
        t.settle();
        t.attr.nlink += 1;
        t.attr.ctime = now();
        let kind = t.kind;
        dir_mut(self)?.insert(name, ino, kind);
        self.touch_dir();
        Ok(())
    }

    fn remove(&mut self, _s: &Sleepable, name: &[u8], child: &mut dyn Node) -> Result<(), Errno> {
        let c = downcast(child)?;
        c.settle();
        dir_mut(self)?.remove(name).ok_or(Errno::ENOENT)?;
        c.attr.nlink -= 1;
        c.attr.ctime = now();
        self.touch_dir();
        Ok(())
    }

    fn rmdir(
        &mut self,
        _s: &Sleepable,
        name: &[u8],
        child: &mut dyn DirectoryNode,
    ) -> Result<(), Errno> {
        let c = downcast(child)?;
        if !c.dir()?.entries.is_empty() {
            return Err(Errno::ENOTEMPTY);
        }
        dir_mut(self)?.remove(name).ok_or(Errno::ENOENT)?;
        c.attr.nlink = 0;
        self.attr.nlink -= 1;
        self.touch_dir();
        Ok(())
    }

    fn readdir(
        &self,
        _s: &Sleepable,
        from: u64,
        f: &mut dyn FnMut(DirEntry<'_>) -> bool,
    ) -> Result<(), Errno> {
        let d = self.dir()?;
        if from == 0
            && !f(DirEntry {
                name: b".",
                ino: self.ino,
                kind: Kind::Directory,
                next: 1,
            })
        {
            return Ok(());
        }
        if from <= 1
            && !f(DirEntry {
                name: b"..",
                ino: d.parent,
                kind: Kind::Directory,
                next: 2,
            })
        {
            return Ok(());
        }
        for &c in d.order.range(from.max(2)..) {
            let Some((name, ino, kind)) = d.entries.get(&c) else {
                continue;
            };
            if !f(DirEntry {
                name,
                ino: *ino,
                kind: *kind,
                next: c + 1,
            }) {
                break;
            }
        }
        Ok(())
    }
}

/// A node as its kind's operations.
fn ops_of(n: Box<TmpNode>) -> NodeOps {
    match n.kind {
        Kind::Regular => NodeOps::Regular(n),
        Kind::Directory => NodeOps::Directory(n),
        Kind::Symlink => NodeOps::Symlink(n),
        k => NodeOps::Other(k, n),
    }
}

impl FileSystem for TmpFs {
    fn root(&self) -> u64 {
        ROOT_INO
    }

    fn load(&self, _s: &Sleepable, ino: u64) -> Result<NodeOps, Errno> {
        let n = self.shared.nodes.lock().remove(&ino).ok_or(Errno::ENOENT)?;
        Ok(ops_of(n))
    }

    fn pathconf(&self, kind: Kind, name: u32) -> Result<i64, Errno> {
        use abi::fcntl::*;
        match name {
            _PC_LINK_MAX => Ok(LINK_MAX as i64),
            _PC_SYMLINK_MAX | _PC_PATH_MAX => Ok(PATH_MAX as i64),
            _PC_NAME_MAX => Ok(NAME_MAX as i64),
            _PC_PIPE_BUF if matches!(kind, Kind::Directory | Kind::Fifo) => Ok(512),
            _PC_PIPE_BUF => Err(Errno::EINVAL),
            _PC_CHOWN_RESTRICTED | _PC_NO_TRUNC | _PC_SYNC_IO | _PC_HAS_HIDDENSYSTEM => Ok(1),
            _PC_FILESIZEBITS => Ok(64),
            _PC_MIN_HOLE_SIZE => Ok(4096),
            _ => crate::mount::std_pathconf(name),
        }
    }

    fn statfs(&self, _s: &Sleepable) -> Result<FsStats, Errno> {
        let nodes = self.shared.usage.lock().1;
        // `tmpfs_statfs`: the mount's `size` in pages; with none, what is
        // used and plenty free (FreeBSD: the memory available).
        let used = self.shared.pages_used();
        let total = match self.shared.max_pages {
            u64::MAX => used + (1 << 20),
            max => max.max(used),
        };
        Ok(FsStats {
            bsize: 4096,
            iosize: 4096,
            blocks: total,
            bfree: total - used,
            bavail: i64::try_from(total - used).unwrap_or(i64::MAX),
            files: nodes + (1 << 20),
            ffree: 1 << 20,
            ..FsStats::default()
        })
    }

    fn rename(&self, _s: &Sleepable, mut r: Rename<'_>) -> Result<(), Errno> {
        let t = now();
        let from_kind = r.from.kind();
        let from = downcast(r.from.node_mut())?;
        let from_dir = downcast(r.from_dir)?;
        let to_dir_ino;
        // The target's old entry goes first.
        if let Some((_, old)) = r.to {
            let old = downcast(old.node_mut())?;
            let td: &mut TmpNode = match r.to_dir.as_deref_mut() {
                Some(d) => downcast(d)?,
                None => &mut *from_dir,
            };
            dir_mut(td)?.remove(r.to_name).ok_or(Errno::ENOENT)?;
            if old.kind == Kind::Directory {
                if !old.dir()?.entries.is_empty() {
                    return Err(Errno::ENOTEMPTY);
                }
                old.attr.nlink = 0;
                td.attr.nlink -= 1;
            } else {
                old.attr.nlink -= 1;
            }
            old.settle();
            old.attr.ctime = t;
        }
        dir_mut(from_dir)?
            .remove(r.from_name)
            .ok_or(Errno::ENOENT)?;
        from_dir.touch_dir();
        match r.to_dir {
            Some(d) => {
                let td = downcast(d)?;
                dir_mut(td)?.insert(r.to_name, r.from_ino, from_kind);
                td.touch_dir();
                to_dir_ino = td.ino;
                if from_kind == Kind::Directory {
                    td.attr.nlink += 1;
                    from_dir.attr.nlink -= 1;
                }
            }
            None => {
                dir_mut(from_dir)?.insert(r.to_name, r.from_ino, from_kind);
                to_dir_ino = from_dir.ino;
            }
        }
        if let Data::Directory(d) = &mut from.data {
            d.parent = to_dir_ino;
        }
        from.settle();
        from.attr.ctime = t;
        Ok(())
    }

    fn caches_created(&self) -> bool {
        false
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
