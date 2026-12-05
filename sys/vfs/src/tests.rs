// SPDX-License-Identifier: BSD-2-Clause
//! The VFS on the host: tarfs over the ustar sample bsdtar wrote (see
//! lib/data/ustar's tests) with a fixed tree mounted on it, and tmpfs for
//! everything that changes, including random operation sequences checked
//! against a model.

#![allow(unsafe_code)]

extern crate std;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::errno::Errno;
use abi::time::Timespec;
use sched::Sleepable;

use super::namei::{Found, Lookup, Namespace};
use super::tree::{Builder, Leaf, ROOT_INO};
use super::*;

const SAMPLE: &[u8] = include_bytes!("../../../lib/data/ustar/src/testdata/sample.tar");
const DEEP: &[u8] = b"a/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/\
cccccccccccccccccccccccccccccccccccccccccccccccccc/file.txt";

fn s() -> Sleepable {
    // SAFETY: a host test thread may sleep.
    unsafe { Sleepable::assume() }
}

fn info(name: &'static str, flags: u64) -> MountInfo {
    MountInfo {
        type_name: name,
        flags,
        from: Vec::new(),
        io_size: 4096,
    }
}

/// The sample archive at `/`, and a small tree mounted on `/a` (made for
/// the purpose: `inner/up -> ..`).
fn namespace() -> Namespace {
    let s = s();
    let tar = tarfs::mount(ustar::Archive::new(SAMPLE)).unwrap();
    let root = Mount::new(
        info("tarfs", abi::mount::MNT_RDONLY),
        alloc::boxed::Box::new(tar),
    );
    let ns = Namespace::new(&s, root).unwrap();
    let zero = Timespec::default();
    let mut b = Builder::new(Meta::root(0o555, zero));
    b.dir(b"inner", Meta::root(0o755, zero)).unwrap();
    b.leaf(
        b"inner/up",
        Meta::root(0o777, zero),
        Leaf::Symlink(b"..".as_slice().into()),
        Meta::root(0o755, zero),
    )
    .unwrap();
    let other = Mount::new(
        info("devfs", abi::mount::MNT_RDONLY),
        alloc::boxed::Box::new(b.finish()),
    );
    // The archive has no spare directory to mount on; `a` will do.
    let covered = lookup(&ns, b"/a", true).unwrap();
    ns.mount(&s, covered, other, b"/a").unwrap();
    ns
}

/// Pages on the heap, for tmpfs's files.
#[derive(Default)]
struct HeapPages {
    pages: std::sync::Mutex<std::collections::HashMap<u64, alloc::boxed::Box<[u8; 4096]>>>,
    next: core::sync::atomic::AtomicU64,
}

impl HeapPages {
    fn insert(&self, page: alloc::boxed::Box<[u8; 4096]>) -> vm::Pfn {
        let n = self
            .next
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            + 1;
        self.pages.lock().unwrap().insert(n, page);
        vm::Pfn(n)
    }

    fn live(&self) -> usize {
        self.pages.lock().unwrap().len()
    }
}

// SAFETY: no `page_ptr` of its own: the default lends no address.
unsafe impl vm::object::PageOps for HeapPages {
    fn unmap(&self, _s: &sched::Sleepable, _cut: &[vm::object::Evicted]) {}

    fn alloc_zeroed(&self) -> Option<vm::Pfn> {
        Some(self.insert(alloc::boxed::Box::new([0; 4096])))
    }

    fn alloc_copy(&self, from: vm::Pfn) -> Option<vm::Pfn> {
        let copy = alloc::boxed::Box::new(*self.pages.lock().unwrap()[&from.0]);
        Some(self.insert(copy))
    }

    fn alloc_filled(&self, fill: &mut dyn FnMut(&mut [u8])) -> Option<vm::Pfn> {
        let mut page = alloc::boxed::Box::new([0; 4096]);
        fill(&mut page[..]);
        Some(self.insert(page))
    }

    fn free(&self, pfn: vm::Pfn) {
        assert!(
            self.pages.lock().unwrap().remove(&pfn.0).is_some(),
            "double free"
        );
    }

    fn access(&self, pfn: vm::Pfn, f: &mut dyn FnMut(vm::object::PageBytes<'_>)) {
        let mut pages = self.pages.lock().unwrap();
        f(vm::object::PageBytes::over(
            &mut pages.get_mut(&pfn.0).expect("freed page")[..],
        ));
    }
}

fn heap_pages() -> &'static HeapPages {
    alloc::boxed::Box::leak(alloc::boxed::Box::default())
}

/// A tmpfs with its own pages.
fn tmpfs_mount(pages: &'static HeapPages) -> Arc<Mount> {
    Mount::new(
        info("tmpfs", 0),
        alloc::boxed::Box::new(tmpfs::TmpFs::new(0o755, 0, 0, pages)),
    )
}

/// A tmpfs as the root, with its own pages.
fn tmp_with(pages: &'static HeapPages) -> Namespace {
    Namespace::new(&s(), tmpfs_mount(pages)).unwrap()
}

/// A tmpfs as the root.
fn tmp() -> Namespace {
    tmp_with(heap_pages())
}

fn lookup_as(ns: &Namespace, cred: &Cred, path: &[u8], follow: bool) -> Result<Arc<Vnode>, Errno> {
    let root = Arc::clone(ns.root());
    ns.lookup(
        &s(),
        &Lookup {
            start: &root,
            root: &root,
            follow,
            beneath: false,
            create: false,
            cred,
        },
        path,
    )
}

fn lookup(ns: &Namespace, path: &[u8], follow: bool) -> Result<Arc<Vnode>, Errno> {
    lookup_as(ns, &Cred::root(), path, follow)
}

fn try_parent(ns: &Namespace, path: &[u8]) -> Result<(Arc<Vnode>, Vec<u8>), Errno> {
    let root = Arc::clone(ns.root());
    let cred = Cred::root();
    let p = ns.parent_of(
        &s(),
        &Lookup {
            start: &root,
            root: &root,
            follow: false,
            beneath: false,
            create: false,
            cred: &cred,
        },
        path,
    )?;
    Ok((p.dir, p.name.to_vec()))
}

fn parent(ns: &Namespace, path: &[u8]) -> (Arc<Vnode>, Vec<u8>) {
    try_parent(ns, path).unwrap()
}

fn mk(ns: &Namespace, path: &[u8], node: NewNode) -> Result<Arc<Vnode>, Errno> {
    mk_as(ns, &Cred::root(), path, node)
}

fn mk_as(ns: &Namespace, cred: &Cred, path: &[u8], node: NewNode) -> Result<Arc<Vnode>, Errno> {
    let (dir, name) = try_parent(ns, path)?;
    let c = Create {
        mode: if node == NewNode::Directory {
            0o755
        } else {
            0o644
        },
        uid: cred.uid,
        gid: cred.gid,
        time: Timespec::default(),
    };
    ops::create(&s(), &dir, &name, &node, &c, cred, true).map(|(v, _)| v)
}

fn rm(ns: &Namespace, path: &[u8], dir_wanted: bool) -> Result<(), Errno> {
    let (dir, name) = try_parent(ns, path)?;
    ops::remove(&s(), &dir, &name, &Cred::root(), dir_wanted)
}

fn mv(ns: &Namespace, from: &[u8], to: &[u8]) -> Result<(), Errno> {
    let (fd, fname) = try_parent(ns, from)?;
    let (td, tname) = try_parent(ns, to)?;
    ops::rename(&s(), &fd, &fname, &td, &tname, &Cred::root(), false)
}

fn read_all(v: &Vnode) -> Vec<u8> {
    let mut buf = alloc::vec![0; 1 << 16];
    let mut r = ReadBuf::new(&mut buf);
    v.read_at(&s(), 0, &mut r).unwrap();
    r.filled().to_vec()
}

fn write_all(v: &Vnode, at: u64, data: &[u8]) {
    let n = v.write_at(&s(), at, &mut WriteBuf::new(data)).unwrap();
    assert_eq!(n, data.len());
}

fn names(v: &Vnode) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    v.readdir(&s(), 0, &mut |e| {
        out.push(e.name.to_vec());
        true
    })
    .unwrap();
    out
}

#[test]
fn tarfs_files_links_and_directories() {
    let ns = namespace();
    let s = s();
    let sh = lookup(&ns, b"/rescue/sh", true).unwrap();
    assert_eq!(read_all(&sh), b"#!/bin/sh\necho crunched\n");
    let st = sh.stat(&s).unwrap();
    assert_eq!(st.st_mode, abi::stat::S_IFREG | 0o555);
    assert_eq!(st.st_nlink, 3);
    assert_eq!(st.st_size, 24);
    assert_eq!(st.st_dev, ns.root().mount().id);
    // Hard links are the same vnode, and lookups meet at one vnode.
    let ls = lookup(&ns, b"rescue/ls", true).unwrap();
    assert!(Arc::ptr_eq(&ls, &sh));
    // The symlink is followed unless asked not to.
    assert!(Arc::ptr_eq(&lookup(&ns, b"/shell", true).unwrap(), &sh));
    let link = lookup(&ns, b"/shell", false).unwrap();
    assert_eq!(
        link.stat(&s).unwrap().st_mode & abi::stat::S_IFMT,
        abi::stat::S_IFLNK
    );
    // The root is inode 2, and a directory's links count its subdirectories.
    let root = lookup(&ns, b"/", true).unwrap();
    assert_eq!(root.ino(), ROOT_INO);
    let rescue = lookup(&ns, b"/rescue", true).unwrap();
    assert_eq!(rescue.stat(&s).unwrap().st_nlink, 2);
    assert_eq!(rescue.stat(&s).unwrap().st_mode, abi::stat::S_IFDIR | 0o755);
    // Read-only.
    assert_eq!(rm(&ns, b"/rescue/sh", false), Err(Errno::EROFS));
}

#[test]
fn implied_directories_and_long_paths() {
    let tar = tarfs::mount(ustar::Archive::new(SAMPLE)).unwrap();
    let ns = Namespace::new(
        &s(),
        Mount::new(
            info("tarfs", abi::mount::MNT_RDONLY),
            alloc::boxed::Box::new(tar),
        ),
    )
    .unwrap();
    let deep = lookup(&ns, DEEP, true).unwrap();
    assert_eq!(read_all(&deep), b"deep\n");
}

#[test]
fn lookup_errors() {
    let ns = namespace();
    assert_eq!(lookup(&ns, b"", true).unwrap_err(), Errno::ENOENT);
    assert_eq!(lookup(&ns, b"/nope", true).unwrap_err(), Errno::ENOENT);
    assert_eq!(lookup(&ns, b"/nope/x", true).unwrap_err(), Errno::ENOENT);
    assert_eq!(
        lookup(&ns, b"/rescue/sh/x", true).unwrap_err(),
        Errno::ENOTDIR
    );
    assert_eq!(
        lookup(&ns, b"/rescue/sh/", true).unwrap_err(),
        Errno::ENOTDIR
    );
    let long = [b'x'; 256];
    assert_eq!(lookup(&ns, &long, true).unwrap_err(), Errno::ENAMETOOLONG);
    // A trailing slash follows a symlink... and this one is to a file.
    assert_eq!(lookup(&ns, b"/shell/", false).unwrap_err(), Errno::ENOTDIR);
}

#[test]
fn dot_dot_and_mounts() {
    let ns = namespace();
    // Slashes and dots collapse; `..` stops at the root.
    let a = lookup(&ns, b"//rescue/./../../../rescue//sh", true).unwrap();
    assert_eq!(a.ino(), lookup(&ns, b"/rescue/sh", true).unwrap().ino());
    // `/a` is now the mounted tree's root.
    let mounted = lookup(&ns, b"/a", true).unwrap();
    assert_ne!(mounted.mount().id, ns.root().mount().id);
    assert_eq!(mounted.ino(), ROOT_INO);
    let inner = lookup(&ns, b"/a/inner", true).unwrap();
    // `..` from the mounted root goes to the parent of the covered directory.
    let up = lookup(&ns, b"/a/inner/../..", true).unwrap();
    assert!(Arc::ptr_eq(&up, ns.root()));
    // A relative symlink resolves from its own directory.
    assert!(Arc::ptr_eq(
        &lookup(&ns, b"/a/inner/up", true).unwrap(),
        &mounted
    ));
    assert!(Arc::ptr_eq(
        &lookup(&ns, b"/a/inner/up/inner", true).unwrap(),
        &inner
    ));
    // What was under the covered directory is hidden.
    assert_eq!(
        lookup(
            &ns,
            b"/a/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            true
        )
        .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(inner.mount().on(), b"/a");
}

#[test]
fn symlink_loops() {
    let zero = Timespec::default();
    let mut b = Builder::new(Meta::root(0o755, zero));
    let m = Meta::root(0o777, zero);
    b.leaf(b"loop", m, Leaf::Symlink(b"loop".as_slice().into()), m)
        .unwrap();
    b.leaf(b"empty", m, Leaf::Symlink(b"".as_slice().into()), m)
        .unwrap();
    let ns = Namespace::new(
        &s(),
        Mount::new(info("t", 0), alloc::boxed::Box::new(b.finish())),
    )
    .unwrap();
    assert_eq!(lookup(&ns, b"/loop", true).unwrap_err(), Errno::ELOOP);
    assert!(lookup(&ns, b"/loop", false).is_ok());
    assert_eq!(lookup(&ns, b"/empty", true).unwrap_err(), Errno::ENOENT);
}

#[test]
fn missing_last_component() {
    let ns = namespace();
    let root = Arc::clone(ns.root());
    let cred = Cred::root();
    let l = Lookup {
        start: &root,
        root: &root,
        follow: true,
        beneath: false,
        create: false,
        cred: &cred,
    };
    match ns.resolve(&s(), &l, b"/rescue/new").unwrap() {
        Found::Missing { dir, name } => {
            assert!(Arc::ptr_eq(&dir, &lookup(&ns, b"/rescue", true).unwrap()));
            assert_eq!(&*name, b"new");
        }
        Found::Vnode(_) => panic!("found a file that does not exist"),
    }
    assert!(ns.resolve(&s(), &l, b"/nope/new").is_err());
}

#[test]
fn a_miss_to_create_is_not_cached() {
    let ns = namespace();
    let root = Arc::clone(ns.root());
    let cred = Cred::root();
    let mut l = Lookup {
        start: &root,
        root: &root,
        follow: true,
        beneath: false,
        create: true,
        cred: &cred,
    };
    let rescue = lookup(&ns, b"/rescue", true).unwrap();
    assert!(matches!(
        ns.resolve(&s(), &l, b"/rescue/new").unwrap(),
        Found::Missing { .. }
    ));
    assert!(crate::cache::lookup(&rescue, b"new").is_none());
    // Any other lookup's miss is.
    l.create = false;
    assert!(matches!(
        ns.resolve(&s(), &l, b"/rescue/new").unwrap(),
        Found::Missing { .. }
    ));
    assert!(matches!(
        crate::cache::lookup(&rescue, b"new"),
        Some(crate::cache::Hit::Negative)
    ));
    // A lookup for the vnode alone ends at that negative entry.
    assert_eq!(
        lookup(&ns, b"/rescue/new", true).unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        lookup(&ns, b"/rescue/new/", true).unwrap_err(),
        Errno::ENOENT
    );
}

#[test]
fn beneath() {
    let ns = namespace();
    let rescue = lookup(&ns, b"/rescue", true).unwrap();
    let root = Arc::clone(ns.root());
    let cred = Cred::root();
    let l = Lookup {
        start: &rescue,
        root: &root,
        follow: true,
        beneath: true,
        create: false,
        cred: &cred,
    };
    assert!(ns.lookup(&s(), &l, b"sh").is_ok());
    assert!(ns.lookup(&s(), &l, b"./../rescue/sh").is_err());
    assert_eq!(
        ns.lookup(&s(), &l, b"/rescue/sh").unwrap_err(),
        Errno::ENOTCAPABLE
    );
    assert_eq!(ns.lookup(&s(), &l, b"..").unwrap_err(), Errno::ENOTCAPABLE);
}

#[test]
fn paths_of_directories() {
    let ns = namespace();
    let path = |p: &[u8]| {
        let v = lookup(&ns, p, true).unwrap();
        ns.path_of(&s(), &v, ns.root()).unwrap()
    };
    assert_eq!(path(b"/"), b"/");
    assert_eq!(path(b"/rescue"), b"/rescue");
    assert_eq!(path(b"/a"), b"/a");
    assert_eq!(path(b"/a/inner/up/inner"), b"/a/inner");
}

#[test]
fn directory_entries_in_order_with_dot_entries() {
    let ns = namespace();
    let rescue = lookup(&ns, b"/rescue", true).unwrap();
    let n = names(&rescue);
    assert_eq!(&n[..2], &[b".".to_vec(), b"..".to_vec()]);
    let mut sorted = n[2..].to_vec();
    sorted.sort();
    assert_eq!(n[2..], sorted[..]);
}

#[test]
fn type_numbers_match_freebsd() {
    assert_eq!(type_num("ufs"), 0x35);
    assert_eq!(type_num("devfs"), 0x71);
    assert_eq!(type_num("tmpfs"), 0x87);
}

#[test]
fn tmpfs_create_read_write_truncate() {
    let ns = tmp();
    let s = s();
    let f = mk(&ns, b"/f", NewNode::Regular).unwrap();
    assert!(Arc::ptr_eq(&lookup(&ns, b"/f", true).unwrap(), &f));
    write_all(&f, 0, b"hello");
    write_all(&f, 10, b"world");
    assert_eq!(read_all(&f), b"hello\0\0\0\0\0world");
    assert_eq!(f.stat(&s).unwrap().st_size, 15);
    // O_EXCL on an existing name, and the other answers.
    assert_eq!(mk(&ns, b"/f", NewNode::Regular).unwrap_err(), Errno::EEXIST);
    assert_eq!(
        mk(&ns, b"/f/x", NewNode::Regular).unwrap_err(),
        Errno::ENOTDIR
    );
    ops::setattr(
        &s,
        &f,
        &SetAttr {
            size: Some(3),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    assert_eq!(read_all(&f), b"hel");
    let d = mk(&ns, b"/d", NewNode::Directory).unwrap();
    assert_eq!(
        ops::setattr(
            &s,
            &d,
            &SetAttr {
                size: Some(0),
                ..SetAttr::default()
            },
            &Cred::root(),
            false
        ),
        Err(Errno::EISDIR)
    );
}

#[test]
fn tmpfs_pages_holes_and_freeing() {
    let pages = heap_pages();
    let ns = tmp_with(pages);
    let s = s();
    let f = mk(&ns, b"/f", NewNode::Regular).unwrap();
    // A write far out leaves a hole: only the written page exists.
    write_all(&f, 3 * 4096 + 10, b"end");
    assert_eq!(f.stat(&s).unwrap().st_size, 3 * 4096 + 13);
    assert_eq!(pages.live(), 1);
    // `SEEK_DATA` and `SEEK_HOLE` (`tmpfs_seek_data`, `tmpfs_seek_hole`):
    // the hole first, the data in the fourth page, the end a hole.
    assert_eq!(f.seek_extent(&s, 0, false), Ok(Some(0)));
    assert_eq!(f.seek_extent(&s, 100, true), Ok(Some(3 * 4096)));
    assert_eq!(
        f.seek_extent(&s, 3 * 4096 + 5, true),
        Ok(Some(3 * 4096 + 5))
    );
    assert_eq!(f.seek_extent(&s, 3 * 4096, false), Ok(Some(3 * 4096 + 13)));
    ops::setattr(
        &s,
        &f,
        &SetAttr {
            size: Some(8 * 4096),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    assert_eq!(f.seek_extent(&s, 4 * 4096, true), Err(Errno::ENXIO));
    assert_eq!(f.seek_extent(&s, 4 * 4096, false), Ok(Some(4 * 4096)));
    ops::setattr(
        &s,
        &f,
        &SetAttr {
            size: Some(3 * 4096 + 13),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    let all = read_all(&f);
    assert!(all[..3 * 4096 + 10].iter().all(|&b| b == 0));
    assert_eq!(&all[3 * 4096 + 10..], b"end");
    // Truncating into a page zeroes its tail, so growing reads zeros.
    write_all(&f, 0, &[7; 100]);
    let size = |n| SetAttr {
        size: Some(n),
        ..SetAttr::default()
    };
    ops::setattr(&s, &f, &size(50), &Cred::root(), false).unwrap();
    assert_eq!(pages.live(), 1, "the pages past the end went");
    ops::setattr(&s, &f, &size(100), &Cred::root(), false).unwrap();
    let all = read_all(&f);
    assert!(all[..50].iter().all(|&b| b == 7) && all[50..].iter().all(|&b| b == 0));
    // Another holder of the object keeps nothing of what is cut off.
    let object = f.object(&s).unwrap();
    // The file holds it too, so unmapping a mapping of it (a program's
    // text) must not free the file's pages.
    assert!(!object.one_mapping());
    write_all(&f, 8192, b"x");
    assert_eq!(pages.live(), 2);
    ops::setattr(&s, &f, &size(10), &Cred::root(), false).unwrap();
    assert_eq!(pages.live(), 1);
    drop(object);
    // The pages go with the file.
    drop(f);
    rm(&ns, b"/f", false).unwrap();
    assert_eq!(pages.live(), 0);
}

#[test]
fn tmpfs_link_counts_and_removal() {
    let ns = tmp();
    let s = s();
    let root = Arc::clone(ns.root());
    assert_eq!(root.stat(&s).unwrap().st_nlink, 2);
    let d = mk(&ns, b"/d", NewNode::Directory).unwrap();
    assert_eq!(root.stat(&s).unwrap().st_nlink, 3);
    assert_eq!(d.stat(&s).unwrap().st_nlink, 2);
    let f = mk(&ns, b"/d/f", NewNode::Regular).unwrap();
    let (dir, _) = parent(&ns, b"/d/g");
    ops::link(&s, &f, &dir, b"g", &Cred::root()).unwrap();
    assert_eq!(f.stat(&s).unwrap().st_nlink, 2);
    assert!(Arc::ptr_eq(&lookup(&ns, b"/d/g", true).unwrap(), &f));
    // A directory cannot be unlinked, linked, or removed while not empty.
    assert_eq!(rm(&ns, b"/d", false), Err(Errno::EPERM));
    assert_eq!(
        ops::link(&s, &d, &root, b"d2", &Cred::root()),
        Err(Errno::EPERM)
    );
    assert_eq!(rm(&ns, b"/d", true), Err(Errno::ENOTEMPTY));
    assert_eq!(rm(&ns, b"/d/f", true), Err(Errno::ENOTDIR));
    assert_eq!(rm(&ns, b"/d/.", true), Err(Errno::EINVAL));
    assert_eq!(rm(&ns, b"/d/..", true), Err(Errno::EINVAL));
    assert_eq!(rm(&ns, b"/", true), Err(Errno::EISDIR));
    rm(&ns, b"/d/f", false).unwrap();
    assert_eq!(f.stat(&s).unwrap().st_nlink, 1);
    rm(&ns, b"/d/g", false).unwrap();
    rm(&ns, b"/d", true).unwrap();
    assert_eq!(root.stat(&s).unwrap().st_nlink, 2);
    assert_eq!(lookup(&ns, b"/d", true).unwrap_err(), Errno::ENOENT);
}

#[test]
fn an_unlinked_open_file_lives_until_its_last_use() {
    let ns = tmp();
    let s = s();
    let f = mk(&ns, b"/f", NewNode::Regular).unwrap();
    write_all(&f, 0, b"still here");
    let open = f.use_ref();
    drop(f);
    rm(&ns, b"/f", false).unwrap();
    assert_eq!(read_all(&open), b"still here");
    assert_eq!(open.stat(&s).unwrap().st_nlink, 0);
    let v = Arc::clone(open.vnode());
    drop(open);
    // The last use freed it, and its vnode is doomed.
    assert!(v.is_doomed(&s));
    assert_eq!(v.stat(&s).unwrap_err(), Errno::EBADF);
}

#[test]
fn the_name_cache_answers_and_is_kept_right() {
    let ns = tmp();
    assert_eq!(lookup(&ns, b"/x", true).unwrap_err(), Errno::ENOENT);
    let root = Arc::clone(ns.root());
    assert!(matches!(
        cache::lookup(&root, b"x"),
        Some(cache::Hit::Negative)
    ));
    // A creation takes the negative entry out (tmpfs leaves the new name
    // for a lookup to enter, as FreeBSD's does).
    let x = mk(&ns, b"/x", NewNode::Regular).unwrap();
    assert!(cache::lookup(&root, b"x").is_none());
    assert!(Arc::ptr_eq(&lookup(&ns, b"/x", true).unwrap(), &x));
    match cache::lookup(&root, b"x") {
        Some(cache::Hit::Positive(v)) => assert!(Arc::ptr_eq(&v, &x)),
        other => panic!("{other:?}"),
    }
    mv(&ns, b"/x", b"/y").unwrap();
    assert_eq!(lookup(&ns, b"/x", true).unwrap_err(), Errno::ENOENT);
    assert!(Arc::ptr_eq(&lookup(&ns, b"/y", true).unwrap(), &x));
    rm(&ns, b"/y", false).unwrap();
    assert_eq!(lookup(&ns, b"/y", true).unwrap_err(), Errno::ENOENT);
}

#[test]
fn a_purge_takes_only_the_vnodes_own_entries() {
    let ns = tmp();
    let root = Arc::clone(ns.root());
    let d = mk(&ns, b"/d", NewNode::Directory).unwrap();
    let a = mk(&ns, b"/d/a", NewNode::Regular).unwrap();
    let b = mk(&ns, b"/d/b", NewNode::Regular).unwrap();
    for (p, v) in [(&b"/d/a"[..], &a), (b"/d/b", &b)] {
        assert!(Arc::ptr_eq(&lookup(&ns, p, true).unwrap(), v));
    }
    assert_eq!(lookup(&ns, b"/d/none", true).unwrap_err(), Errno::ENOENT);
    let positive = |dir: &Arc<Vnode>, name: &[u8], v: &Arc<Vnode>| matches!(cache::lookup(dir, name), Some(cache::Hit::Positive(x)) if Arc::ptr_eq(&x, v));
    // A file: the entry naming it goes; its siblings' stay.
    cache::purge(&a);
    assert!(cache::lookup(&d, b"a").is_none());
    assert!(positive(&d, b"b", &b));
    assert!(matches!(
        cache::lookup(&d, b"none"),
        Some(cache::Hit::Negative)
    ));
    // A directory: the entries in it and the one naming it.
    assert!(positive(&root, b"d", &d));
    cache::purge(&d);
    assert!(cache::lookup(&d, b"b").is_none());
    assert!(cache::lookup(&d, b"none").is_none());
    assert!(cache::lookup(&root, b"d").is_none());
    // Looked up again, all is entered again.
    assert!(Arc::ptr_eq(&lookup(&ns, b"/d/b", true).unwrap(), &b));
    assert!(positive(&d, b"b", &b));
}

#[test]
fn idle_vnodes_are_reclaimed_and_found_again() {
    let ns = tmp();
    let s = s();
    for i in 0..50 {
        let f = mk(&ns, std::format!("/f{i}").as_bytes(), NewNode::Regular).unwrap();
        write_all(&f, 0, std::format!("file {i}").as_bytes());
    }
    let m = Arc::clone(ns.root().mount());
    // The root and fifty files; none in use, so all but the root may go.
    assert_eq!(m.vnodes(), 51);
    let keep = lookup(&ns, b"/f7", true).unwrap();
    // The longest unused go first; one held is never taken.
    assert_eq!(m.prune(&s, 10), 10);
    assert_eq!(m.vnodes(), 41);
    assert_eq!(m.prune(&s, usize::MAX), 39);
    assert_eq!(m.vnodes(), 2);
    assert!(!keep.is_doomed(&s));
    // The name cache does not keep them, and a lookup loads them again.
    for i in [0, 7, 49] {
        let v = lookup(&ns, std::format!("/f{i}").as_bytes(), true).unwrap();
        assert_eq!(read_all(&v), std::format!("file {i}").as_bytes());
    }
    assert!(Arc::ptr_eq(&lookup(&ns, b"/f7", true).unwrap(), &keep));
}

#[test]
fn rename_rules() {
    let ns = tmp();
    let s = s();
    mk(&ns, b"/a", NewNode::Directory).unwrap();
    mk(&ns, b"/a/b", NewNode::Directory).unwrap();
    mk(&ns, b"/f", NewNode::Regular).unwrap();
    mk(&ns, b"/g", NewNode::Regular).unwrap();
    mk(&ns, b"/e", NewNode::Directory).unwrap();
    // A directory may not go under itself.
    assert_eq!(mv(&ns, b"/a", b"/a/b/c"), Err(Errno::EINVAL));
    // Kinds must match; a directory replaces only an empty one.
    assert_eq!(mv(&ns, b"/a", b"/f"), Err(Errno::ENOTDIR));
    assert_eq!(mv(&ns, b"/f", b"/a"), Err(Errno::EISDIR));
    assert_eq!(mv(&ns, b"/e", b"/a"), Err(Errno::ENOTEMPTY));
    assert_eq!(mv(&ns, b"/missing", b"/z"), Err(Errno::ENOENT));
    assert_eq!(mv(&ns, b"/f", b"/."), Err(Errno::EINVAL));
    // A file over a file: the target goes.
    let f = lookup(&ns, b"/f", true).unwrap();
    let g = lookup(&ns, b"/g", true).unwrap();
    mv(&ns, b"/f", b"/g").unwrap();
    assert!(Arc::ptr_eq(&lookup(&ns, b"/g", true).unwrap(), &f));
    assert!(g.is_doomed(&s));
    // A directory into another: `..` and the link counts follow.
    let a = lookup(&ns, b"/a", true).unwrap();
    let e = lookup(&ns, b"/e", true).unwrap();
    mv(&ns, b"/a", b"/e/a").unwrap();
    assert!(Arc::ptr_eq(&lookup(&ns, b"/e/a/..", true).unwrap(), &e));
    assert_eq!(e.stat(&s).unwrap().st_nlink, 3);
    assert_eq!(ns.path_of(&s, &a, ns.root()).unwrap(), b"/e/a");
    // Two names for one file: nothing happens.
    let (dir, _) = parent(&ns, b"/h");
    ops::link(&s, &f, &dir, b"h", &Cred::root()).unwrap();
    mv(&ns, b"/g", b"/h").unwrap();
    assert_eq!(f.stat(&s).unwrap().st_nlink, 2);
}

#[test]
fn rename_noreplace_refuses_any_target() {
    let ns = tmp();
    let s = s();
    mk(&ns, b"/d", NewNode::Directory).unwrap();
    mk(&ns, b"/f", NewNode::Regular).unwrap();
    mk(&ns, b"/g", NewNode::Regular).unwrap();
    mk(&ns, b"/d/x", NewNode::Regular).unwrap();
    let mvn = |from: &[u8], to: &[u8]| {
        let (fd, fname) = try_parent(&ns, from)?;
        let (td, tname) = try_parent(&ns, to)?;
        ops::rename(&s, &fd, &fname, &td, &tname, &Cred::root(), true)
    };
    // In one directory and across two; before the kinds are compared, and
    // for a second name of the file itself.
    assert_eq!(mvn(b"/f", b"/g"), Err(Errno::EEXIST));
    assert_eq!(mvn(b"/f", b"/d/x"), Err(Errno::EEXIST));
    assert_eq!(mvn(b"/f", b"/d"), Err(Errno::EEXIST));
    let f = lookup(&ns, b"/f", true).unwrap();
    let (dir, _) = parent(&ns, b"/h");
    ops::link(&s, &f, &dir, b"h", &Cred::root()).unwrap();
    assert_eq!(mvn(b"/f", b"/h"), Err(Errno::EEXIST));
    // A free name is taken as by `rename`.
    mvn(b"/f", b"/d/y").unwrap();
    assert!(Arc::ptr_eq(&lookup(&ns, b"/d/y", true).unwrap(), &f));
    assert!(lookup(&ns, b"/f", true).is_err());
}

#[test]
fn the_lockless_walk_crosses_mounts_and_lets_them_go() {
    let ns = tmp();
    let s = s();
    let d = mk(&ns, b"/m", NewNode::Directory).unwrap();
    let other = tmpfs_mount(heap_pages());
    ns.mount(&s, Arc::clone(&d), Arc::clone(&other), b"/m")
        .unwrap();
    let root = other.root(&s).unwrap();
    let x = mk(&ns, b"/m/x", NewNode::Regular).unwrap();
    // Twice: the first fills the cache, the second walks it unlocked.
    for _ in 0..2 {
        assert!(Arc::ptr_eq(&lookup(&ns, b"/m", true).unwrap(), &root));
        assert!(Arc::ptr_eq(&lookup(&ns, b"/m/./x", true).unwrap(), &x));
        assert_eq!(lookup(&ns, b"/m/y", true).unwrap_err(), Errno::ENOENT);
        assert_eq!(lookup(&ns, b"/m/x/", true).unwrap_err(), Errno::ENOTDIR);
    }
    drop((x, root));
    ns.unmount(&s, &other, false).unwrap();
    // The covered directory again, empty.
    assert!(Arc::ptr_eq(&lookup(&ns, b"/m", true).unwrap(), &d));
    assert_eq!(lookup(&ns, b"/m/x", true).unwrap_err(), Errno::ENOENT);
}

#[test]
fn renaming_across_mounts_is_exdev() {
    let ns = tmp();
    let s = s();
    let d = mk(&ns, b"/m", NewNode::Directory).unwrap();
    mk(&ns, b"/f", NewNode::Regular).unwrap();
    let other = tmpfs_mount(heap_pages());
    ns.mount(&s, d, Arc::clone(&other), b"/m").unwrap();
    assert_eq!(mv(&ns, b"/f", b"/m/f"), Err(Errno::EXDEV));
    // Busy while in use; then gone.
    let inside = mk(&ns, b"/m/x", NewNode::Regular).unwrap();
    assert_eq!(rm(&ns, b"/m", true), Err(Errno::EBUSY));
    let open = inside.use_ref();
    assert_eq!(ns.unmount(&s, &other, false), Err(Errno::EBUSY));
    drop(open);
    drop(inside);
    ns.unmount(&s, &other, false).unwrap();
    assert_eq!(lookup(&ns, b"/m/x", true).unwrap_err(), Errno::ENOENT);
}

#[test]
fn mounts_update_and_all_unmount_at_shutdown() {
    use abi::mount::{MNT_NOATIME, MNT_RDONLY};
    let ns = tmp();
    let s = s();
    let d = mk(&ns, b"/m", NewNode::Directory).unwrap();
    let other = tmpfs_mount(heap_pages());
    ns.mount(&s, d, Arc::clone(&other), b"/m").unwrap();
    let d = mk(&ns, b"/m/n", NewNode::Directory).unwrap();
    let inner = tmpfs_mount(heap_pages());
    ns.mount(&s, d, Arc::clone(&inner), b"/m/n").unwrap();
    // A file system that cannot change between read-only and read-write
    // refuses, and stays as it was; other flags just change.
    let before = other.flags();
    assert_eq!(
        other.update(&s, MNT_RDONLY, MNT_RDONLY, false),
        Err(Errno::EOPNOTSUPP)
    );
    assert_eq!(other.flags(), before);
    assert!(!other.read_only());
    other.update(&s, MNT_NOATIME, MNT_NOATIME, false).unwrap();
    assert_eq!(other.flags(), before | MNT_NOATIME);
    // Busy or not, everything goes, the innermost first.
    let _open = mk(&ns, b"/m/n/f", NewNode::Regular).unwrap().use_ref();
    assert!(ns.unmount_all(&s).is_empty());
    assert_eq!(ns.mounts().len(), 1);
}

#[test]
fn getdirentries_packs_and_resumes_across_changes() {
    let ns = tmp();
    let s = s();
    for i in 0..20 {
        mk(&ns, std::format!("/e{i:02}").as_bytes(), NewNode::Regular).unwrap();
    }
    let root = Arc::clone(ns.root());
    // A small buffer: a few records at a time.
    let mut seen = Vec::new();
    let mut cookie = 0;
    loop {
        let mut out = Vec::new();
        cookie = ops::getdirentries(&s, &root, cookie, 120, &mut out).unwrap();
        if out.is_empty() {
            break;
        }
        let mut at = 0;
        while at < out.len() {
            let reclen = usize::from(u16::from_ne_bytes([out[at + 16], out[at + 17]]));
            let namlen = usize::from(u16::from_ne_bytes([out[at + 20], out[at + 21]]));
            seen.push(out[at + 24..at + 24 + namlen].to_vec());
            at += reclen;
        }
        // Removing what was already returned changes nothing to come.
        if seen.len() == 5 {
            rm(&ns, b"/e00", false).unwrap();
        }
    }
    assert_eq!(seen.len(), 22);
    assert_eq!(seen[0], b".");
    assert_eq!(seen[21], b"e19");
    // Too small for one record.
    assert_eq!(
        ops::getdirentries(&s, &root, 0, 8, &mut Vec::new()),
        Err(Errno::EINVAL)
    );
}

#[test]
fn permissions_for_others() {
    let ns = tmp();
    let s = s();
    let user = Cred::user(1001, 1001, &[]);
    let d = mk(&ns, b"/d", NewNode::Directory).unwrap();
    // Root's 0755 directory: others may search it but not create in it.
    assert_eq!(
        mk_as(&ns, &user, b"/d/x", NewNode::Regular).unwrap_err(),
        Errno::EACCES
    );
    ops::setattr(
        &s,
        &d,
        &SetAttr {
            mode: Some(0o1777),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    let mine = mk_as(&ns, &user, b"/d/mine", NewNode::Regular).unwrap();
    assert_eq!(mine.stat(&s).unwrap().st_uid, 1001);
    let theirs = mk(&ns, b"/d/theirs", NewNode::Regular).unwrap();
    // Sticky: only the owner (or root) removes an entry.
    let (dir, _) = parent(&ns, b"/d/theirs");
    assert_eq!(
        ops::remove(&s, &dir, b"theirs", &user, false),
        Err(Errno::EPERM)
    );
    ops::remove(&s, &dir, b"mine", &user, false).unwrap();
    // Only the owner changes the mode; only root gives a file away.
    assert_eq!(
        ops::setattr(
            &s,
            &theirs,
            &SetAttr {
                mode: Some(0o600),
                ..SetAttr::default()
            },
            &user,
            false
        ),
        Err(Errno::EPERM)
    );
    ops::setattr(
        &s,
        &theirs,
        &SetAttr {
            mode: Some(0o600),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    let a = theirs.attr(&s).unwrap();
    assert_eq!(
        ops::access(&a, Kind::Regular, &user, ops::VREAD),
        Err(Errno::EACCES)
    );
    assert_eq!(
        ops::access(&a, Kind::Regular, &Cred::root(), ops::VREAD),
        Ok(())
    );
    // Root executes only what some execute bit allows.
    assert_eq!(
        ops::access(&a, Kind::Regular, &Cred::root(), ops::VEXEC),
        Err(Errno::EACCES)
    );
    // A directory others cannot search hides its contents.
    ops::setattr(
        &s,
        &d,
        &SetAttr {
            mode: Some(0o700),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    assert_eq!(
        lookup_as(&ns, &user, b"/d/theirs", true).unwrap_err(),
        Errno::EACCES
    );
}

#[test]
fn immutable_files_refuse_change() {
    let ns = tmp();
    let s = s();
    let f = mk(&ns, b"/f", NewNode::Regular).unwrap();
    ops::setattr(
        &s,
        &f,
        &SetAttr {
            flags: Some(abi::stat::SF_IMMUTABLE),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    assert_eq!(rm(&ns, b"/f", false), Err(Errno::EPERM));
    assert_eq!(
        ops::setattr(
            &s,
            &f,
            &SetAttr {
                mode: Some(0o600),
                ..SetAttr::default()
            },
            &Cred::root(),
            false
        ),
        Err(Errno::EPERM)
    );
    ops::setattr(
        &s,
        &f,
        &SetAttr {
            flags: Some(0),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    rm(&ns, b"/f", false).unwrap();
}

/// What the model says a path is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Model {
    File(Vec<u8>),
    Dir,
}

/// Random creates, writes, links, removals, and renames on tmpfs, each
/// result (success or the errno) checked against a model of paths, and
/// the whole tree compared with the model at the end.
#[test]
fn random_operations_match_a_model() {
    let ns = tmp();
    let mut model: BTreeMap<Vec<u8>, Model> = BTreeMap::new();
    let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let paths: Vec<Vec<u8>> = ["/a", "/b", "/c", "/a/x", "/a/y", "/b/x", "/b/z", "/a/x/q"]
        .iter()
        .map(|p| p.as_bytes().to_vec())
        .collect();
    // Why the walk to `p`'s directory fails, if it does: the first
    // ancestor missing (`ENOENT`) or a file (`ENOTDIR`), as namei finds it.
    let walk = |model: &BTreeMap<Vec<u8>, Model>, p: &[u8]| -> Result<(), Errno> {
        for (i, &b) in p.iter().enumerate().skip(1) {
            if b == b'/' {
                match model.get(&p[..i]) {
                    None => return Err(Errno::ENOENT),
                    Some(Model::File(_)) => return Err(Errno::ENOTDIR),
                    Some(Model::Dir) => {}
                }
            }
        }
        Ok(())
    };
    for round in 0..5000 {
        let pick = |r: u64| paths[usize::try_from(r % paths.len() as u64).unwrap_or(0)].clone();
        let p = pick(next());
        let q = pick(next());
        let reach = walk(&model, &p);
        let parent_ok = reach.is_ok();
        match next() % 6 {
            0 | 1 => {
                let dir = next() % 2 == 0;
                let got = mk(
                    &ns,
                    &p,
                    if dir {
                        NewNode::Directory
                    } else {
                        NewNode::Regular
                    },
                )
                .map(drop);
                let want = if let Err(e) = reach {
                    Err(e)
                } else if model.contains_key(&p) {
                    Err(Errno::EEXIST)
                } else {
                    model.insert(
                        p.clone(),
                        if dir {
                            Model::Dir
                        } else {
                            Model::File(Vec::new())
                        },
                    );
                    Ok(())
                };
                assert_eq!(
                    got,
                    want,
                    "round {round}: create {:?}",
                    core::str::from_utf8(&p)
                );
            }
            2 => {
                if let Some(Model::File(data)) = model.get_mut(&p) {
                    let v = lookup(&ns, &p, true).unwrap();
                    let byte = next().to_le_bytes()[0];
                    write_all(&v, data.len() as u64, &[byte]);
                    data.push(byte);
                }
            }
            3 => {
                let got = rm(&ns, &p, false);
                let want = match model.get(&p) {
                    None if !parent_ok => reach,
                    None => Err(Errno::ENOENT),
                    Some(Model::Dir) => Err(Errno::EPERM),
                    Some(Model::File(_)) => {
                        model.remove(&p);
                        Ok(())
                    }
                };
                assert_eq!(
                    got,
                    want,
                    "round {round}: unlink {:?}",
                    core::str::from_utf8(&p)
                );
            }
            4 => {
                let got = rm(&ns, &p, true);
                let has_children = model
                    .keys()
                    .any(|k| k.len() > p.len() && k.starts_with(&p) && k[p.len()] == b'/');
                let want = match model.get(&p) {
                    None if !parent_ok => reach,
                    None => Err(Errno::ENOENT),
                    Some(Model::File(_)) => Err(Errno::ENOTDIR),
                    Some(Model::Dir) if has_children => Err(Errno::ENOTEMPTY),
                    Some(Model::Dir) => {
                        model.remove(&p);
                        Ok(())
                    }
                };
                assert_eq!(
                    got,
                    want,
                    "round {round}: rmdir {:?}",
                    core::str::from_utf8(&p)
                );
            }
            _ => {
                // Renames only between files that exist and fresh names in
                // existing directories, to keep the model simple.
                let qparent_ok = walk(&model, &q).is_ok();
                if let (Some(Model::File(data)), true) = (model.get(&p).cloned(), qparent_ok)
                    && !matches!(model.get(&q), Some(Model::Dir))
                {
                    mv(&ns, &p, &q).unwrap();
                    if p != q {
                        model.remove(&p);
                        model.insert(q.clone(), Model::File(data));
                    }
                }
            }
        }
    }
    // The tree is the model.
    for (p, m) in &model {
        let v = lookup(&ns, p, false).unwrap();
        match m {
            Model::Dir => assert!(v.is_dir()),
            Model::File(data) => assert_eq!(&read_all(&v), data),
        }
    }
    for p in &paths {
        if !model.contains_key(p) {
            assert!(
                lookup(&ns, p, false).is_err(),
                "{:?} should not exist",
                core::str::from_utf8(p)
            );
        }
    }
}

/// A tmpfs that keeps POSIX.1e ACLs, as a UFS mount with `acls` does.
fn acl_tmp() -> Namespace {
    let m = Mount::new(
        info("tmpfs", abi::mount::MNT_ACLS),
        alloc::boxed::Box::new(tmpfs::TmpFs::new(0o755, 0, 0, heap_pages())),
    );
    Namespace::new(&s(), m).unwrap()
}

fn ae(tag: u32, id: u32, perm: u32) -> abi::acl::AclEntry {
    abi::acl::AclEntry {
        ae_tag: tag,
        ae_id: id,
        ae_perm: perm,
        ..Default::default()
    }
}

#[test]
fn posix1e_acls_are_checked_and_stored_as_oldacl() {
    use abi::acl::*;
    let none = ACL_UNDEFINED_ID;
    let base = |extra: &[abi::acl::AclEntry]| {
        let mut v = alloc::vec![ae(ACL_USER_OBJ, none, 6), ae(ACL_GROUP_OBJ, none, 4)];
        v.extend_from_slice(extra);
        v.push(ae(ACL_OTHER, none, 0));
        acl::Acl(v)
    };
    assert_eq!(base(&[]).check(), Ok(()));
    // A named user needs a mask; ids belong on named entries only.
    assert_eq!(base(&[ae(ACL_USER, 1001, 6)]).check(), Err(Errno::EINVAL));
    let mut named = base(&[ae(ACL_USER, 1001, 6), ae(ACL_MASK, none, 7)]);
    assert_eq!(named.check(), Ok(()));
    assert_eq!(
        base(&[ae(ACL_USER, none, 6), ae(ACL_MASK, none, 7)]).check(),
        Err(Errno::EINVAL)
    );
    // An id on an entry that takes none is dropped (libc leaves 0 there).
    let mut zeros = acl::Acl(alloc::vec![
        ae(ACL_USER_OBJ, 0, 7),
        ae(ACL_GROUP_OBJ, 0, 5),
        ae(ACL_MASK, 5, 7),
        ae(ACL_OTHER, 0, 0),
    ]);
    assert_eq!(zeros.check(), Ok(()));
    assert!(zeros.0.iter().all(|e| e.ae_id == none));
    assert_eq!(base(&[ae(ACL_MASK, none, 8)]).check(), Err(Errno::EINVAL));
    // The mask, not the owning group, is the mode's group class.
    assert_eq!(named.to_mode(), Some(0o670));
    assert_eq!(acl::new_file_mode(0o4666, &named), 0o4660);
    let b = named.encode().unwrap();
    assert_eq!(b.len(), core::mem::size_of::<OldAcl>());
    assert_eq!(acl::Acl::decode(&b), Ok(named));
    assert_eq!(acl::Acl::decode(&b[1..]), Err(Errno::EPERM));
}

#[test]
fn acls_grant_named_users_and_groups() {
    use abi::acl::*;
    let ns = acl_tmp();
    let s = s();
    let f = mk(&ns, b"/f", NewNode::Regular).unwrap();
    let none = ACL_UNDEFINED_ID;
    let a = acl::Acl(alloc::vec![
        ae(ACL_USER_OBJ, none, 6),
        ae(ACL_USER, 1001, 6),
        ae(ACL_GROUP_OBJ, none, 4),
        ae(ACL_MASK, none, 6),
        ae(ACL_OTHER, none, 0),
    ]);
    let alice = Cred::user(1001, 1001, &[]);
    let bob = Cred::user(1002, 1002, &[]);
    let wheel = Cred::user(1003, 1003, &[0]);
    // Only the owner sets it.
    assert_eq!(
        acl::set(&s, &f, &alice, acl::Type::Access, Some(&a)),
        Err(Errno::EPERM)
    );
    acl::set(&s, &f, &Cred::root(), acl::Type::Access, Some(&a)).unwrap();
    assert_eq!(f.attr(&s).unwrap().mode, 0o660);
    assert_eq!(acl::get(&s, &f, acl::Type::Access), Ok(a.clone()));
    assert_eq!(
        acl::access(&s, &f, &alice, ops::VREAD | ops::VWRITE),
        Ok(())
    );
    assert_eq!(acl::access(&s, &f, &bob, ops::VREAD), Err(Errno::EACCES));
    assert_eq!(acl::access(&s, &f, &wheel, ops::VREAD), Ok(()));
    assert_eq!(acl::access(&s, &f, &wheel, ops::VWRITE), Err(Errno::EACCES));
    // chmod moves the mask, and with it what alice may do.
    let chmod = SetAttr {
        mode: Some(0o640),
        ..SetAttr::default()
    };
    ops::setattr(&s, &f, &chmod, &Cred::root(), false).unwrap();
    let got = acl::get(&s, &f, acl::Type::Access).unwrap();
    assert!(got.0.contains(&ae(ACL_MASK, none, 4)));
    assert!(got.0.contains(&ae(ACL_USER, 1001, 6)));
    assert_eq!(acl::access(&s, &f, &alice, ops::VWRITE), Err(Errno::EACCES));
    // Without a stored ACL, the mode's three entries.
    let g = mk(&ns, b"/g", NewNode::Regular).unwrap();
    assert_eq!(
        acl::get(&s, &g, acl::Type::Access),
        Ok(acl::Acl::of_mode(0o644))
    );
    assert_eq!(acl::get(&s, &g, acl::Type::Default), Err(Errno::EINVAL));
    assert_eq!(acl::get(&s, &g, acl::Type::Nfs4), Err(Errno::EINVAL));
}

#[test]
fn default_acls_are_inherited() {
    use abi::acl::*;
    let ns = acl_tmp();
    let s = s();
    let d = mk(&ns, b"/d", NewNode::Directory).unwrap();
    let none = ACL_UNDEFINED_ID;
    let dacl = acl::Acl(alloc::vec![
        ae(ACL_USER_OBJ, none, 7),
        ae(ACL_USER, 1001, 7),
        ae(ACL_GROUP_OBJ, none, 5),
        ae(ACL_MASK, none, 7),
        ae(ACL_OTHER, none, 0),
    ]);
    assert_eq!(
        acl::get(&s, &d, acl::Type::Default),
        Ok(acl::Acl::default())
    );
    acl::set(&s, &d, &Cred::root(), acl::Type::Default, Some(&dacl)).unwrap();
    // A file takes no permission the default ACL withholds, and its
    // access ACL is the default one in line with its mode.
    let f = mk(&ns, b"/d/f", NewNode::Regular).unwrap();
    assert_eq!(f.attr(&s).unwrap().mode, 0o640);
    let got = acl::get(&s, &f, acl::Type::Access).unwrap();
    assert!(got.0.contains(&ae(ACL_USER, 1001, 7)));
    assert!(got.0.contains(&ae(ACL_MASK, none, 4)));
    assert!(got.0.contains(&ae(ACL_OTHER, none, 0)));
    // A directory inherits the default ACL itself, too.
    let e = mk(&ns, b"/d/e", NewNode::Directory).unwrap();
    assert_eq!(e.attr(&s).unwrap().mode, 0o750);
    assert_eq!(acl::get(&s, &e, acl::Type::Default), Ok(dacl));
    // Deleting it: only a default ACL goes.
    assert_eq!(
        acl::set(&s, &f, &Cred::root(), acl::Type::Access, None),
        Err(Errno::EINVAL)
    );
    acl::set(&s, &d, &Cred::root(), acl::Type::Default, None).unwrap();
    assert_eq!(
        acl::get(&s, &d, acl::Type::Default),
        Ok(acl::Acl::default())
    );
    let g = mk(&ns, b"/d/g", NewNode::Regular).unwrap();
    assert_eq!(g.attr(&s).unwrap().mode, 0o644);
}

#[test]
fn acls_need_a_mount_that_keeps_them() {
    let ns = tmp();
    let s = s();
    let f = mk(&ns, b"/f", NewNode::Regular).unwrap();
    assert_eq!(acl::get(&s, &f, acl::Type::Access), Err(Errno::EOPNOTSUPP));
    let a = acl::Acl::of_mode(0o600);
    assert_eq!(
        acl::set(&s, &f, &Cred::root(), acl::Type::Access, Some(&a)),
        Err(Errno::EOPNOTSUPP)
    );
}

/// Records an inotify read returned: (watch, mask, cookie, name).
fn inotify_records(b: &[u8]) -> Vec<(i32, u32, u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < b.len() {
        let word = |i: usize| u32::from_ne_bytes(b[at + 4 * i..at + 4 * i + 4].try_into().unwrap());
        let len = word(3) as usize;
        let name = &b[at + 16..at + 16 + len];
        let name = name.split(|&c| c == 0).next().unwrap_or(&[]).to_vec();
        out.push((word(0).cast_signed(), word(1), word(2), name));
        at += 16 + len;
    }
    out
}

/// One test, since the queue limit it changes is global.
#[test]
fn inotify_watches_and_events() {
    use abi::inotify::*;
    use core::sync::atomic::Ordering;
    let s = s();
    let ns = tmp();
    let d = mk(&ns, b"/d", NewNode::Directory).unwrap();
    let sc = inotify::Inotify::new(0, 0);
    let all = |sc: &inotify::Inotify| inotify_records(&sc.read(1 << 16).unwrap_or_default());
    let wd = sc.add_watch(&s, &d, IN_ALL_EVENTS).unwrap();
    assert_eq!(wd, 1);
    assert_eq!(sc.read(4096), Err(Errno::EAGAIN));

    // Names made and removed in the directory, a write to one through its
    // name (twice: coalesced), and the directory's own listing.
    let f = mk(&ns, b"/d/f", NewNode::Regular).unwrap();
    write_all(&f, 0, b"x");
    write_all(&f, 1, b"y");
    mk(&ns, b"/d/sub", NewNode::Directory).unwrap();
    names(&d);
    let mut out = Vec::new();
    ops::getdirentries(&s, &d, 0, 4096, &mut out).unwrap();
    rm(&ns, b"/d/sub", true).unwrap();
    assert_eq!(
        all(&sc),
        [
            (wd, IN_CREATE, 0, b"f".to_vec()),
            (wd, IN_MODIFY, 0, b"f".to_vec()),
            (wd, IN_CREATE | IN_ISDIR, 0, b"sub".to_vec()),
            (wd, IN_ACCESS | IN_ISDIR, 0, Vec::new()),
            (wd, IN_DELETE | IN_ISDIR, 0, b"sub".to_vec()),
        ]
    );

    // A rename's halves share a cookie; a file watched itself hears it
    // moved, then deleted.
    let wf = sc.add_watch(&s, &f, IN_MOVE_SELF | IN_DELETE_SELF).unwrap();
    assert_ne!(wf, wd);
    mv(&ns, b"/d/f", b"/d/g").unwrap();
    let r = all(&sc);
    // The file's own event first, as `vn_inotify` logs it.
    assert_eq!(r.len(), 3, "{r:?}");
    assert_eq!(r[0], (wf, IN_MOVE_SELF, 0, Vec::new()));
    assert_eq!(
        (r[1].0, r[1].1, &r[1].3[..]),
        (wd, IN_MOVED_FROM, &b"f"[..])
    );
    assert_eq!((r[2].0, r[2].1, &r[2].3[..]), (wd, IN_MOVED_TO, &b"g"[..]));
    assert_eq!(r[1].2, r[2].2);
    rm(&ns, b"/d/g", false).unwrap();
    assert_eq!(
        all(&sc),
        [
            (wf, IN_DELETE_SELF, 0, Vec::new()),
            (wf, IN_IGNORED, 0, Vec::new()),
            (wd, IN_DELETE, 0, b"g".to_vec()),
        ]
    );

    // Updating a watch, and the flags that refuse to.
    assert_eq!(
        sc.add_watch(&s, &d, IN_CREATE | IN_MASK_CREATE),
        Err(Errno::EEXIST)
    );
    assert_eq!(sc.add_watch(&s, &d, IN_CREATE), Ok(wd));
    assert_eq!(sc.add_watch(&s, &d, IN_DELETE | IN_MASK_ADD), Ok(wd));

    // A full queue ends with one overflow record.
    inotify::MAX_QUEUED_EVENTS.store(2, Ordering::Relaxed);
    for name in [&b"/d/a"[..], b"/d/b", b"/d/c", b"/d/e"] {
        mk(&ns, name, NewNode::Regular).unwrap();
    }
    inotify::MAX_QUEUED_EVENTS.store(16384, Ordering::Relaxed);
    let r = all(&sc);
    assert_eq!(r.len(), 3, "{r:?}");
    assert_eq!(r[2], (-1, IN_Q_OVERFLOW, 0, Vec::new()));

    // A read too small for the first record.
    mk(&ns, b"/d/h", NewNode::Regular).unwrap();
    assert_eq!(sc.read(16), Err(Errno::EINVAL));
    assert_eq!(sc.pending_bytes(), 16 + name_size(1));

    // One-shot, and removal.
    let e = lookup(&ns, b"/d/e", false).unwrap();
    let we = sc.add_watch(&s, &e, IN_ATTRIB | IN_ONESHOT).unwrap();
    ops::setattr(
        &s,
        &e,
        &SetAttr {
            mode: Some(0o600),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    ops::setattr(
        &s,
        &e,
        &SetAttr {
            mode: Some(0o644),
            ..SetAttr::default()
        },
        &Cred::root(),
        false,
    )
    .unwrap();
    let r = all(&sc);
    assert_eq!(
        &r[r.len() - 2..],
        [
            (we, IN_ATTRIB, 0, Vec::new()),
            (we, IN_IGNORED, 0, Vec::new())
        ]
    );
    assert_eq!(sc.rm_watch(we), Err(Errno::EINVAL));
    sc.rm_watch(wd).unwrap();
    assert_eq!(all(&sc), [(wd, IN_IGNORED, 0, Vec::new())]);
    mk(&ns, b"/d/i", NewNode::Regular).unwrap();
    assert_eq!(sc.read(4096), Err(Errno::EAGAIN));
    sc.close();
    assert_eq!(inotify::WATCHES.load(Ordering::Relaxed), 0);
}

/// A nullfs of `from` mounted on `on`, as the kernel's `nmount` makes one.
fn null_mount(
    ns: &Namespace,
    from: &[u8],
    on: &[u8],
    opts: nullfs::Options,
    flags: u64,
) -> Arc<Mount> {
    let s = s();
    let lower = lookup(ns, from, true).unwrap();
    let covered = lookup(ns, on, true).unwrap();
    let fs = nullfs::NullFs::new(&lower, opts).unwrap();
    let m = Mount::new(info("nullfs", flags), alloc::boxed::Box::new(fs));
    m.fs()
        .as_any()
        .downcast_ref::<nullfs::NullFs>()
        .unwrap()
        .attach(&m)
        .unwrap();
    ns.mount(&s, covered, Arc::clone(&m), on).unwrap();
    m
}

#[test]
fn nullfs_shows_the_lower_tree_and_changes_it() {
    let ns = tmp();
    let s = s();
    mk(&ns, b"/lower", NewNode::Directory).unwrap();
    mk(&ns, b"/mnt", NewNode::Directory).unwrap();
    let a = mk(&ns, b"/lower/a", NewNode::Regular).unwrap();
    write_all(&a, 0, b"hello");
    let null = null_mount(&ns, b"/lower", b"/mnt", nullfs::Options::default(), 0);
    let ua = lookup(&ns, b"/mnt/a", true).unwrap();
    assert_eq!(read_all(&ua), b"hello");
    // The lower file's number, this mount's device (`null_getattr`).
    let (ls, us) = (a.stat(&s).unwrap(), ua.stat(&s).unwrap());
    assert_eq!(ls.st_ino, us.st_ino);
    assert_ne!(ls.st_dev, us.st_dev);
    assert_eq!(us.st_dev, null.id);
    // One page cache: the same object, writes seen both ways.
    assert!(Arc::ptr_eq(&a.object(&s).unwrap(), &ua.object(&s).unwrap()));
    write_all(&ua, 5, b", world");
    assert_eq!(read_all(&a), b"hello, world");
    // One set of advisory locks.
    assert!(core::ptr::eq(a.lockf(), ua.lockf()));
    // Made, listed, renamed, and removed below.
    mk(&ns, b"/mnt/b", NewNode::Regular).unwrap();
    mk(&ns, b"/mnt/d", NewNode::Directory).unwrap();
    assert!(lookup(&ns, b"/lower/b", true).is_ok());
    assert!(lookup(&ns, b"/lower/d", true).unwrap().is_dir());
    let mut want = names(&lookup(&ns, b"/lower", true).unwrap());
    let mut got = names(&lookup(&ns, b"/mnt", true).unwrap());
    want.sort();
    got.sort();
    assert_eq!(got, want);
    mv(&ns, b"/mnt/a", b"/mnt/d/a2").unwrap();
    assert_eq!(lookup(&ns, b"/lower/a", true).unwrap_err(), Errno::ENOENT);
    assert_eq!(
        read_all(&lookup(&ns, b"/lower/d/a2", true).unwrap()),
        b"hello, world"
    );
    assert_eq!(
        read_all(&lookup(&ns, b"/mnt/d/a2", true).unwrap()),
        b"hello, world"
    );
    rm(&ns, b"/mnt/b", false).unwrap();
    assert_eq!(lookup(&ns, b"/lower/b", true).unwrap_err(), Errno::ENOENT);
    // Between this mount and another, even the one below: EXDEV.
    assert_eq!(mv(&ns, b"/mnt/d/a2", b"/lower/x"), Err(Errno::EXDEV));
    assert_eq!(mv(&ns, b"/lower/d/a2", b"/mnt/x"), Err(Errno::EXDEV));
    let (dir, _) = parent(&ns, b"/mnt/x");
    let lower_a2 = lookup(&ns, b"/lower/d/a2", true).unwrap();
    assert_eq!(
        ops::link(&s, &lower_a2, &dir, b"x", &Cred::root()),
        Err(Errno::EXDEV)
    );
    // Links within the layer are made below.
    let ua2 = lookup(&ns, b"/mnt/d/a2", true).unwrap();
    ops::link(&s, &ua2, &dir, b"x", &Cred::root()).unwrap();
    assert_eq!(lower_a2.attr(&s).unwrap().nlink, 2);
    // `..` from the layer's root is the covered directory's parent, and
    // paths name the layer.
    let d = lookup(&ns, b"/mnt/d", true).unwrap();
    assert_eq!(ns.path_of(&s, &d, ns.root()).unwrap(), b"/mnt/d");
    assert_eq!(ns.path_of(&s, &ua2, ns.root()).unwrap(), b"/mnt/d/a2");
    assert!(Arc::ptr_eq(
        &lookup(&ns, b"/mnt/d/../..", true).unwrap(),
        ns.root()
    ));
    // `statfs` counts the lower mount's, with its type number.
    let lower_mount = a.mount();
    let st = null.statfs(&s).unwrap();
    assert_eq!(st.type_num, Some(lower_mount.type_num));
    assert_eq!(st.blocks, lower_mount.statfs(&s).unwrap().blocks);
}

#[test]
fn a_read_only_nullfs_refuses_changes_its_lower_mount_takes() {
    use abi::mount::MNT_RDONLY;
    let ns = tmp();
    let s = s();
    mk(&ns, b"/lower", NewNode::Directory).unwrap();
    mk(&ns, b"/mnt", NewNode::Directory).unwrap();
    mk(&ns, b"/lower/f", NewNode::Regular).unwrap();
    mk(&ns, b"/lower/g", NewNode::Regular).unwrap();
    null_mount(
        &ns,
        b"/lower",
        b"/mnt",
        nullfs::Options::default(),
        MNT_RDONLY,
    );
    let f = lookup(&ns, b"/mnt/f", true).unwrap();
    assert_eq!(
        f.write_at(&s, 0, &mut WriteBuf::new(b"x")).unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        mk(&ns, b"/mnt/new", NewNode::Regular).unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(rm(&ns, b"/mnt/f", false), Err(Errno::EROFS));
    assert_eq!(mv(&ns, b"/mnt/f", b"/mnt/h"), Err(Errno::EROFS));
    let chmod = SetAttr {
        mode: Some(0o600),
        ..SetAttr::default()
    };
    assert_eq!(
        ops::setattr(&s, &f, &chmod, &Cred::root(), false),
        Err(Errno::EROFS)
    );
    // Below, everything still changes, and shows through.
    let lf = lookup(&ns, b"/lower/f", true).unwrap();
    write_all(&lf, 0, b"below");
    assert_eq!(read_all(&f), b"below");
    ops::setattr(&s, &lf, &chmod, &Cred::root(), false).unwrap();
    assert_eq!(f.attr(&s).unwrap().mode, 0o600);
    mv(&ns, b"/lower/g", b"/lower/h").unwrap();
    assert!(lookup(&ns, b"/mnt/h", true).is_ok());
    assert_eq!(lookup(&ns, b"/mnt/g", true).unwrap_err(), Errno::ENOENT);
}

#[test]
fn nullfs_unmounts_only_when_idle_and_keeps_its_lower_mount() {
    let ns = tmp();
    let s = s();
    let lower = tmpfs_mount(heap_pages());
    let d = mk(&ns, b"/lower", NewNode::Directory).unwrap();
    ns.mount(&s, d, Arc::clone(&lower), b"/lower").unwrap();
    mk(&ns, b"/mnt", NewNode::Directory).unwrap();
    let f = mk(&ns, b"/lower/f", NewNode::Regular).unwrap();
    write_all(&f, 0, b"data");
    let null = null_mount(&ns, b"/lower", b"/mnt", nullfs::Options::default(), 0);
    // The lower mount stays while a layer is on it, forced or not.
    assert_eq!(ns.unmount(&s, &lower, false), Err(Errno::EBUSY));
    assert_eq!(ns.unmount(&s, &lower, true), Err(Errno::EBUSY));
    let open = lookup(&ns, b"/mnt/f", true).unwrap().use_ref();
    assert_eq!(ns.unmount(&s, &null, false), Err(Errno::EBUSY));
    // Forced, its files are doomed; the lower one is untouched.
    ns.unmount(&s, &null, true).unwrap();
    assert_eq!(open.stat(&s).unwrap_err(), Errno::EBADF);
    assert_eq!(read_all(&f), b"data");
    drop(open);
    // Gone from above, the lower mount may go.
    drop(f);
    ns.unmount(&s, &lower, false).unwrap();
}

#[test]
fn files_removed_below_are_freed_and_nocache_vnodes_go() {
    let pages = heap_pages();
    let ns = tmp_with(pages);
    let s = s();
    mk(&ns, b"/lower", NewNode::Directory).unwrap();
    mk(&ns, b"/mnt", NewNode::Directory).unwrap();
    mk(&ns, b"/nc", NewNode::Directory).unwrap();
    let cached = null_mount(&ns, b"/lower", b"/mnt", nullfs::Options::default(), 0);
    let nocache = null_mount(
        &ns,
        b"/lower",
        b"/nc",
        nullfs::Options {
            cache: false,
            ..nullfs::Options::default()
        },
        0,
    );
    let f = mk(&ns, b"/mnt/f", NewNode::Regular).unwrap();
    write_all(&f, 0, &[7; 8192]);
    let ino = f.ino();
    let before = pages.live();
    assert!(before >= 2);
    drop(f);
    // Kept while caching, though unused.
    assert!(cached.cached(ino).is_some());
    // Without caching, a vnode goes with its last use.
    let n = lookup(&ns, b"/nc/f", true).unwrap();
    let u = n.use_ref();
    drop(n);
    drop(u);
    assert!(nocache.cached(ino).is_none());
    // Removed below: the idle layered vnode lets go, and the file is freed.
    rm(&ns, b"/lower/f", false).unwrap();
    assert!(cached.cached(ino).is_none());
    assert_eq!(pages.live(), before - 2);
    // Open through the layer, it lives until closed.
    let g = mk(&ns, b"/lower/g", NewNode::Regular).unwrap();
    write_all(&g, 0, b"kept");
    drop(g);
    let open = lookup(&ns, b"/mnt/g", true).unwrap().use_ref();
    rm(&ns, b"/mnt/g", false).unwrap();
    assert_eq!(read_all(&open), b"kept");
    assert_eq!(open.stat(&s).unwrap().st_nlink, 0);
    drop(open);
    assert_eq!(lookup(&ns, b"/lower/g", true).unwrap_err(), Errno::ENOENT);
}

#[test]
fn nullfs_mounts_a_file_over_a_file_and_shares_its_counts() {
    let ns = tmp();
    let s = s();
    let lf = mk(&ns, b"/file", NewNode::Regular).unwrap();
    write_all(&lf, 0, b"contents");
    mk(&ns, b"/over", NewNode::Regular).unwrap();
    let m = null_mount(&ns, b"/file", b"/over", nullfs::Options::default(), 0);
    let uf = lookup(&ns, b"/over", true).unwrap();
    assert!(uf.is_mount_root());
    assert_eq!(read_all(&uf), b"contents");
    // A program running it below keeps it from being written above.
    lf.add_text().unwrap();
    assert_eq!(uf.add_writer(), Err(Errno::ETXTBSY));
    lf.drop_text();
    uf.add_writer().unwrap();
    assert_eq!(lf.add_text(), Err(Errno::ETXTBSY));
    uf.drop_writer();
    drop(uf);
    ns.unmount(&s, &m, false).unwrap();
}
