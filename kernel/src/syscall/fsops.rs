// SPDX-License-Identifier: BSD-2-Clause
//! System calls that change the file system: `mkdir`, `unlink`, `rmdir`,
//! `rename`, `link`, `symlink`, `mknod`, `mkfifo` (each with its `*at`
//! form), the attribute calls (`chmod`, `chown`, `utimes` and
//! `utimensat`, `chflags`, `truncate`, with their descriptor and
//! no-follow forms), `fsync`, `sync`, and `nmount`/`unmount`. The rules
//! live in the generic layer (`vfs::ops`); these decode arguments, find
//! the files, and apply FreeBSD's per-call details (mode masks, flags,
//! errno choices).
//!
//! Behavior reference: sys/kern/vfs_syscalls.c, sys/kern/vfs_mount.c.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use abi::errno::Errno;
use abi::fcntl::{
    AT_EMPTY_PATH, AT_FDCWD, AT_REMOVEDIR, AT_RESOLVE_BENEATH, AT_SYMLINK_FOLLOW,
    AT_SYMLINK_NOFOLLOW, FWRITE,
};
use abi::stat::{ALLPERMS, S_IFBLK, S_IFCHR, S_IFIFO, S_IFMT};
use abi::time::Timespec;
use sched::Sleepable;
use vfs::{Create, NewNode, SetAttr, Vnode};

use super::path::user_path;
use super::{SysResult, int, process};
use crate::fs::{At, Walk};
use crate::proc::Process;
use crate::uaccess::{Plain, UserPtr};

// SAFETY: integers and pointers as integers, padding explicit
// (`abi-check` holds the layout; msdosfs's is pinned in lib/base/abi).
unsafe impl Plain for abi::mount::UfsArgs {}
// SAFETY: as above.
unsafe impl Plain for abi::mount::MsdosfsArgs {}

const ACCESSPERMS: u16 = 0o777;
const S_IFWHT: u16 = 0o160_000;

fn cwd() -> u64 {
    u64::from(AT_FDCWD.cast_unsigned())
}

/// The process's umask.
fn umask(p: &Process) -> u16 {
    p.umask.load(Ordering::Relaxed)
}

pub(super) fn create_as(s: &Sleepable, mode: u16) -> Create {
    let c = crate::fs::cred(s);
    Create {
        mode,
        uid: c.uid,
        gid: c.gid,
        time: crate::fs::now(),
    }
}

/// Makes `node` at `path` from `fd` (the `mk*at` calls), which needs the
/// right that kind of node takes (`CAP_MKDIRAT` and the rest).
fn make(s: &Sleepable, fd: u64, path_ptr: u64, node: &NewNode, mode: u16) -> SysResult {
    use crate::capsicum::rights as R;
    let p = process()?;
    user_path!(path = path_ptr);
    let need = match node {
        NewNode::Directory => R::MKDIRAT,
        NewNode::Fifo => R::MKFIFOAT,
        NewNode::Symlink(_) => R::SYMLINKAT,
        _ => R::MKNODAT,
    };
    let parent = crate::fs::parent_of(s, &p, At::new(int(fd), need), path, false)?;
    if parent.trailing_slash && *node != NewNode::Directory {
        return Err(Errno::ENOENT);
    }
    vfs::ops::create(
        s,
        &parent.dir,
        &parent.name,
        node,
        &create_as(s, mode),
        crate::fs::cred(s),
        true,
    )?;
    Ok(0)
}

/// `mkdirat(fd, path, mode)`.
pub(super) fn mkdirat(s: &Sleepable, fd: u64, path: u64, mode: u64) -> SysResult {
    let p = process()?;
    let mode = (u16::try_from(mode & 0o7777).unwrap_or(0) & ACCESSPERMS) & !umask(&p);
    make(s, fd, path, &NewNode::Directory, mode)
}

/// `mkdir(path, mode)`.
pub(super) fn mkdir(s: &Sleepable, path: u64, mode: u64) -> SysResult {
    mkdirat(s, cwd(), path, mode)
}

/// `mkfifoat(fd, path, mode)`.
pub(super) fn mkfifoat(s: &Sleepable, fd: u64, path: u64, mode: u64) -> SysResult {
    let p = process()?;
    let mode = (u16::try_from(mode & 0o7777).unwrap_or(0) & ALLPERMS) & !umask(&p);
    make(s, fd, path, &NewNode::Fifo, mode)
}

/// `mkfifo(path, mode)`.
pub(super) fn mkfifo(s: &Sleepable, path: u64, mode: u64) -> SysResult {
    mkfifoat(s, cwd(), path, mode)
}

/// `mknodat(fd, path, mode, dev)`: a FIFO, or (the superuser only) a
/// character device node, which outside devfs cannot be opened.
pub(super) fn mknodat(s: &Sleepable, fd: u64, path: u64, mode: u64, dev: u64) -> SysResult {
    let p = process()?;
    let m = u16::try_from(mode & 0o177_777).unwrap_or(0);
    let perm = (m & ALLPERMS) & !umask(&p);
    // Device nodes are the superuser's to make (FreeBSD's
    // `PRIV_VFS_MKNOD_DEV`), with a number (`VNOVAL` is none).
    let device = |node: NewNode| {
        if let Err(e) = p.priv_check(crate::cred::Priv::VfsMknodDev) {
            Err(e)
        } else if dev == u64::MAX {
            Err(Errno::EINVAL)
        } else {
            make(s, fd, path, &node, perm)
        }
    };
    match m & S_IFMT {
        S_IFCHR => device(NewNode::CharDevice(dev)),
        S_IFBLK => device(NewNode::BlockDevice(dev)),
        S_IFIFO => make(s, fd, path, &NewNode::Fifo, perm),
        // No union mounts to need whiteouts.
        S_IFWHT => Err(Errno::EOPNOTSUPP),
        _ => Err(Errno::EINVAL),
    }
}

/// `symlinkat(target, fd, path)`.
pub(super) fn symlinkat(s: &Sleepable, target_ptr: u64, fd: u64, path_ptr: u64) -> SysResult {
    let p = process()?;
    user_path!(target = target_ptr);
    let mode = ACCESSPERMS & !umask(&p);
    make(s, fd, path_ptr, &NewNode::Symlink(target.to_vec()), mode)
}

/// `symlink(target, path)`.
pub(super) fn symlink(s: &Sleepable, target: u64, path: u64) -> SysResult {
    symlinkat(s, target, cwd(), path)
}

/// `funlinkat(dfd, path, fd, flag)` and `unlinkat(fd, path, flag)` (with
/// `fd` -1): `AT_REMOVEDIR` makes it `rmdir`.
pub(super) fn funlinkat(s: &Sleepable, dfd: u64, path_ptr: u64, fd: u64, flag: u64) -> SysResult {
    let flag = u32::try_from(flag).map_err(|_| Errno::EINVAL)?;
    if flag & !(AT_REMOVEDIR | AT_RESOLVE_BENEATH) != 0 {
        return Err(Errno::EINVAL);
    }
    let p = process()?;
    user_path!(path = path_ptr);
    let parent = crate::fs::parent_of(
        s,
        &p,
        At::new(int(dfd), crate::capsicum::rights::UNLINKAT),
        path,
        flag & AT_RESOLVE_BENEATH != 0,
    )?;
    // With a descriptor, it must still be the file the name names.
    if int(fd) != -1 {
        let f = super::io::file(s, &p, fd, &crate::capsicum::rights::NO)?;
        let named = vfs::namei::Namespace::child(s, &parent.dir, &parent.name)?;
        if !f.vnode().is_some_and(|v| Arc::ptr_eq(v, &named)) {
            return Err(Errno::EDEADLK);
        }
    }
    vfs::ops::remove(
        s,
        &parent.dir,
        &parent.name,
        crate::fs::cred(s),
        flag & AT_REMOVEDIR != 0,
    )?;
    Ok(0)
}

/// `unlinkat(fd, path, flag)`.
pub(super) fn unlinkat(s: &Sleepable, fd: u64, path: u64, flag: u64) -> SysResult {
    funlinkat(s, fd, path, u64::MAX, flag)
}

/// `unlink(path)`.
pub(super) fn unlink(s: &Sleepable, path: u64) -> SysResult {
    funlinkat(s, cwd(), path, u64::MAX, 0)
}

/// `rmdir(path)`.
pub(super) fn rmdir(s: &Sleepable, path: u64) -> SysResult {
    funlinkat(s, cwd(), path, u64::MAX, u64::from(AT_REMOVEDIR))
}

/// `renameat(fromfd, from, tofd, to)`.
pub(super) fn renameat(
    s: &Sleepable,
    fromfd: u64,
    from_ptr: u64,
    tofd: u64,
    to_ptr: u64,
) -> SysResult {
    renameat2(s, fromfd, from_ptr, tofd, to_ptr, 0)
}

/// `renameat2(oldfd, old, newfd, new, flags)` (`kern_renameat`):
/// `renameat`, with `AT_RENAME_NOREPLACE` failing with `EEXIST` if the
/// new name exists.
pub(super) fn renameat2(
    s: &Sleepable,
    fromfd: u64,
    from_ptr: u64,
    tofd: u64,
    to_ptr: u64,
    flags: u64,
) -> SysResult {
    let flags = int(flags).cast_unsigned();
    if flags & !abi::fcntl::AT_RENAME_NOREPLACE != 0 {
        return Err(Errno::EINVAL);
    }
    let p = process()?;
    user_path!(from = from_ptr);
    user_path!(to = to_ptr);
    let f = crate::fs::parent_of(
        s,
        &p,
        At::new(int(fromfd), crate::capsicum::rights::RENAMEAT_SOURCE),
        from,
        false,
    )?;
    let t = crate::fs::parent_of(
        s,
        &p,
        At::new(int(tofd), crate::capsicum::rights::RENAMEAT_TARGET),
        to,
        false,
    )?;
    vfs::ops::rename(
        s,
        &f.dir,
        &f.name,
        &t.dir,
        &t.name,
        crate::fs::cred(s),
        flags & abi::fcntl::AT_RENAME_NOREPLACE != 0,
    )?;
    Ok(0)
}

/// `rename(from, to)`.
pub(super) fn rename(s: &Sleepable, from: u64, to: u64) -> SysResult {
    renameat(s, cwd(), from, cwd(), to)
}

/// `linkat(fd1, path1, fd2, path2, flag)`.
pub(super) fn linkat(
    s: &Sleepable,
    fd1: u64,
    path1: u64,
    fd2: u64,
    path2: u64,
    flag: u64,
) -> SysResult {
    let flag = u32::try_from(flag).map_err(|_| Errno::EINVAL)?;
    if flag & !(AT_SYMLINK_FOLLOW | AT_RESOLVE_BENEATH | AT_EMPTY_PATH) != 0 {
        return Err(Errno::EINVAL);
    }
    let p = process()?;
    user_path!(from = path1);
    let walk = Walk {
        follow: flag & AT_SYMLINK_FOLLOW != 0,
        beneath: flag & AT_RESOLVE_BENEATH != 0,
        create: false,
    };
    let target = super::path::at_vnode(
        s,
        &p,
        fd1,
        from,
        walk,
        flag & AT_EMPTY_PATH != 0,
        &crate::capsicum::rights::LINKAT_SOURCE,
    )?;
    // `kern_linkat`: a link to an open file by its descriptor alone is
    // what `fhopen` is, and needs its privilege (`NIRES_EMPTYPATH`).
    if flag & AT_EMPTY_PATH != 0 && from.is_empty() {
        crate::fs::priv_check(crate::cred::Priv::VfsFhopen)?;
    }
    user_path!(to = path2);
    let t = crate::fs::parent_of(
        s,
        &p,
        At::new(int(fd2), crate::capsicum::rights::LINKAT_TARGET),
        to,
        false,
    )?;
    vfs::ops::link(s, &target, &t.dir, &t.name, crate::fs::cred(s))?;
    Ok(0)
}

/// `link(path1, path2)`.
pub(super) fn link(s: &Sleepable, path1: u64, path2: u64) -> SysResult {
    linkat(s, cwd(), path1, cwd(), path2, 0)
}

/// The file an attribute call names: a path from `fd` (following the
/// last link unless `nofollow`), or with `AT_EMPTY_PATH` the descriptor's
/// file.
fn target(
    s: &Sleepable,
    p: &Process,
    fd: u64,
    path_ptr: u64,
    flag: u32,
    need: &abi::capsicum::CapRights,
) -> Result<Arc<Vnode>, Errno> {
    user_path!(path = path_ptr);
    let walk = Walk {
        follow: flag & AT_SYMLINK_NOFOLLOW == 0,
        beneath: flag & AT_RESOLVE_BENEATH != 0,
        create: false,
    };
    super::path::at_vnode(s, p, fd, path, walk, flag & AT_EMPTY_PATH != 0, need)
}

fn check_flags(flag: u64) -> Result<u32, Errno> {
    let flag = u32::try_from(flag).map_err(|_| Errno::EINVAL)?;
    if flag & !(AT_SYMLINK_NOFOLLOW | AT_RESOLVE_BENEATH | AT_EMPTY_PATH) != 0 {
        return Err(Errno::EINVAL);
    }
    Ok(flag)
}

/// The vnode open on `fd`, with the rights in `need`.
fn fd_vnode(s: &Sleepable, fd: u64, need: &abi::capsicum::CapRights) -> Result<Arc<Vnode>, Errno> {
    let f = super::io::current_file(s, fd, need)?;
    // `getvnode`: not an `O_PATH` file, whose operations change nothing.
    if f.is_path() {
        return Err(Errno::EBADF);
    }
    f.vnode().cloned().ok_or(Errno::EINVAL)
}

fn setattr(s: &Sleepable, v: &Vnode, a: &SetAttr) -> SysResult {
    vfs::ops::setattr(s, v, a, crate::fs::cred(s), false)?;
    Ok(0)
}

fn mode_of(mode: u64) -> SetAttr {
    SetAttr {
        mode: Some(u16::try_from(mode & u64::from(ALLPERMS)).unwrap_or(0)),
        ..SetAttr::default()
    }
}

/// `fchmodat(fd, path, mode, flag)`.
pub(super) fn fchmodat(s: &Sleepable, fd: u64, path: u64, mode: u64, flag: u64) -> SysResult {
    let flag = check_flags(flag)?;
    let p = process()?;
    setattr(
        s,
        &*target(s, &p, fd, path, flag, &crate::capsicum::rights::FCHMODAT)?,
        &mode_of(mode),
    )
}

/// `chmod(path, mode)`, and `lchmod` (`nofollow`).
pub(super) fn chmod(s: &Sleepable, path: u64, mode: u64, nofollow: bool) -> SysResult {
    let flag = if nofollow { AT_SYMLINK_NOFOLLOW } else { 0 };
    fchmodat(s, cwd(), path, mode, u64::from(flag))
}

/// `fchmod(fd, mode)`.
pub(super) fn fchmod(s: &Sleepable, fd: u64, mode: u64) -> SysResult {
    let f = super::io::current_file(s, fd, &crate::capsicum::rights::FCHMOD)?;
    if let crate::fs::file::FileKind::Shm(m) = f.kind() {
        #[allow(clippy::cast_possible_truncation, reason = "a mode_t")]
        m.chmod(s, crate::fs::cred(s), mode as u16)?;
        return Ok(0);
    }
    // A socket's mode is what `bind` gives its node (`uipc_chmod`).
    if let crate::fs::file::FileKind::Socket(so) = f.kind() {
        so.so.chmod(int(mode).cast_unsigned())?;
        return Ok(0);
    }
    setattr(
        s,
        &*fd_vnode(s, fd, &crate::capsicum::rights::FCHMOD)?,
        &mode_of(mode),
    )
}

/// A `uid_t`/`gid_t` argument: -1 leaves it.
fn id(a: u64) -> Option<u32> {
    let v = int(a);
    (v != -1).then_some(v.cast_unsigned())
}

fn owner_of(uid: u64, gid: u64) -> SetAttr {
    SetAttr {
        uid: id(uid),
        gid: id(gid),
        ..SetAttr::default()
    }
}

/// `fchownat(fd, path, uid, gid, flag)`.
pub(super) fn fchownat(
    s: &Sleepable,
    fd: u64,
    path: u64,
    uid: u64,
    gid: u64,
    flag: u64,
) -> SysResult {
    let flag = check_flags(flag)?;
    let p = process()?;
    setattr(
        s,
        &*target(s, &p, fd, path, flag, &crate::capsicum::rights::FCHOWNAT)?,
        &owner_of(uid, gid),
    )
}

/// `chown(path, uid, gid)`, and `lchown` (`nofollow`).
pub(super) fn chown(s: &Sleepable, path: u64, uid: u64, gid: u64, nofollow: bool) -> SysResult {
    let flag = if nofollow { AT_SYMLINK_NOFOLLOW } else { 0 };
    fchownat(s, cwd(), path, uid, gid, u64::from(flag))
}

/// `fchown(fd, uid, gid)`.
pub(super) fn fchown(s: &Sleepable, fd: u64, uid: u64, gid: u64) -> SysResult {
    let f = super::io::current_file(s, fd, &crate::capsicum::rights::FCHOWN)?;
    if let crate::fs::file::FileKind::Shm(m) = f.kind() {
        m.chown(s, crate::fs::cred(s), id(uid), id(gid))?;
        return Ok(0);
    }
    setattr(
        s,
        &*fd_vnode(s, fd, &crate::capsicum::rights::FCHOWN)?,
        &owner_of(uid, gid),
    )
}

/// `UTIME_NOW` and `UTIME_OMIT` (`tv_nsec` values).
const UTIME_NOW: i64 = -1;
const UTIME_OMIT: i64 = -2;

/// The times a `utimensat` array asks for, and whether every one given
/// is "now" (which write access permits).
fn times_of(ptr: u64) -> Result<(SetAttr, bool), Errno> {
    let now = crate::fs::now();
    if ptr == 0 {
        return Ok((
            SetAttr {
                atime: Some(now),
                mtime: Some(now),
                ..SetAttr::default()
            },
            true,
        ));
    }
    let ts = UserPtr::<[Timespec; 2]>::new(ptr).read()?;
    let mut a = SetAttr::default();
    let mut all_now = true;
    for (i, t) in ts.iter().enumerate() {
        let v = match t.tv_nsec {
            UTIME_OMIT => None,
            UTIME_NOW => Some(now),
            n if (0..1_000_000_000).contains(&n) => {
                all_now = false;
                Some(*t)
            }
            _ => return Err(Errno::EINVAL),
        };
        if i == 0 {
            a.atime = v;
        } else {
            a.mtime = v;
        }
    }
    Ok((a, all_now))
}

fn set_times(s: &Sleepable, v: &Vnode, times: u64) -> SysResult {
    let (a, now) = times_of(times)?;
    if a.atime.is_none() && a.mtime.is_none() {
        return Ok(0);
    }
    vfs::ops::setattr(s, v, &a, crate::fs::cred(s), now)?;
    Ok(0)
}

/// `utimensat(fd, path, times, flag)`.
pub(super) fn utimensat(s: &Sleepable, fd: u64, path: u64, times: u64, flag: u64) -> SysResult {
    let flag = check_flags(flag)?;
    let p = process()?;
    set_times(
        s,
        &*target(s, &p, fd, path, flag, &crate::capsicum::rights::FUTIMESAT)?,
        times,
    )
}

/// `futimens(fd, times)`.
pub(super) fn futimens(s: &Sleepable, fd: u64, times: u64) -> SysResult {
    set_times(
        s,
        &*fd_vnode(s, fd, &crate::capsicum::rights::FUTIMES)?,
        times,
    )
}

/// The `struct timeval[2]` of `utimes` and friends, as a `utimensat`
/// change (null: now).
fn timevals(ptr: u64) -> Result<(SetAttr, bool), Errno> {
    if ptr == 0 {
        return times_of(0);
    }
    let tv = UserPtr::<[[i64; 2]; 2]>::new(ptr).read()?;
    let mut a = SetAttr::default();
    for (i, [sec, usec]) in tv.iter().enumerate() {
        if !(0..1_000_000).contains(usec) {
            return Err(Errno::EINVAL);
        }
        let t = Timespec {
            tv_sec: *sec,
            tv_nsec: usec * 1000,
        };
        if i == 0 {
            a.atime = Some(t);
        } else {
            a.mtime = Some(t);
        }
    }
    Ok((a, false))
}

/// `utimes(path, tv)`, `lutimes` (`nofollow`).
pub(super) fn utimes(s: &Sleepable, path: u64, tv: u64, nofollow: bool) -> SysResult {
    let p = process()?;
    let flag = if nofollow { AT_SYMLINK_NOFOLLOW } else { 0 };
    let v = target(s, &p, cwd(), path, flag, &crate::capsicum::rights::NO)?;
    let (a, now) = timevals(tv)?;
    vfs::ops::setattr(s, &v, &a, crate::fs::cred(s), now)?;
    Ok(0)
}

/// `futimes(fd, tv)`.
pub(super) fn futimes(s: &Sleepable, fd: u64, tv: u64) -> SysResult {
    let v = fd_vnode(s, fd, &crate::capsicum::rights::FUTIMES)?;
    let (a, now) = timevals(tv)?;
    vfs::ops::setattr(s, &v, &a, crate::fs::cred(s), now)?;
    Ok(0)
}

/// `futimesat(fd, path, tv)`.
pub(super) fn futimesat(s: &Sleepable, fd: u64, path: u64, tv: u64) -> SysResult {
    let p = process()?;
    let v = target(s, &p, fd, path, 0, &crate::capsicum::rights::FUTIMESAT)?;
    let (a, now) = timevals(tv)?;
    vfs::ops::setattr(s, &v, &a, crate::fs::cred(s), now)?;
    Ok(0)
}

fn flags_of(flags: u64) -> Result<SetAttr, Errno> {
    Ok(SetAttr {
        flags: Some(u32::try_from(flags).map_err(|_| Errno::EOPNOTSUPP)?),
        ..SetAttr::default()
    })
}

/// `chflagsat(fd, path, flags, atflag)`.
pub(super) fn chflagsat(s: &Sleepable, fd: u64, path: u64, flags: u64, atflag: u64) -> SysResult {
    let atflag = check_flags(atflag)?;
    let p = process()?;
    setattr(
        s,
        &*target(s, &p, fd, path, atflag, &crate::capsicum::rights::CHFLAGSAT)?,
        &flags_of(flags)?,
    )
}

/// `chflags(path, flags)`, and `lchflags` (`nofollow`).
pub(super) fn chflags(s: &Sleepable, path: u64, flags: u64, nofollow: bool) -> SysResult {
    let flag = if nofollow { AT_SYMLINK_NOFOLLOW } else { 0 };
    chflagsat(s, cwd(), path, flags, u64::from(flag))
}

/// `revoke(path)` (`sys_revoke`): every file open on the device node at
/// `path` is dead, and its device forgets them. The node's owner or the
/// superuser only.
pub(super) fn revoke(s: &Sleepable, path: u64) -> SysResult {
    let p = process()?;
    let v = target(s, &p, cwd(), path, 0, &crate::capsicum::rights::NO)?;
    if v.kind() != vfs::Kind::CharDevice {
        return Err(Errno::EINVAL);
    }
    let a = v.attr(s)?;
    if crate::fs::cred(s).uid != a.uid {
        crate::fs::priv_check(crate::cred::Priv::VfsAdmin)?;
    }
    crate::fs::devfs::revoke(s, &v)?;
    Ok(0)
}

/// `fchflags(fd, flags)`.
pub(super) fn fchflags(s: &Sleepable, fd: u64, flags: u64) -> SysResult {
    setattr(
        s,
        &*fd_vnode(s, fd, &crate::capsicum::rights::FCHFLAGS)?,
        &flags_of(flags)?,
    )
}

fn size_of_len(len: u64) -> Result<SetAttr, Errno> {
    if len.cast_signed() < 0 {
        return Err(Errno::EINVAL);
    }
    Ok(SetAttr {
        size: Some(len),
        ..SetAttr::default()
    })
}

/// `truncate(path, length)`.
pub(super) fn truncate(s: &Sleepable, path: u64, len: u64) -> SysResult {
    let p = process()?;
    let v = target(s, &p, cwd(), path, 0, &crate::capsicum::rights::NO)?;
    setattr(s, &v, &size_of_len(len)?)
}

/// `ftruncate(fd, length)`: the file must be open for writing.
pub(super) fn ftruncate(s: &Sleepable, fd: u64, len: u64) -> SysResult {
    let f = super::io::current_file(s, fd, &crate::capsicum::rights::FTRUNCATE)?;
    if let crate::fs::file::FileKind::Shm(m) = f.kind() {
        if f.flags() & FWRITE == 0 {
            return Err(Errno::EINVAL);
        }
        let len = u64::try_from(len.cast_signed()).map_err(|_| Errno::EINVAL)?;
        m.truncate(s, len)?;
        return Ok(0);
    }
    let v = f.vnode().ok_or(Errno::EINVAL)?;
    if f.flags() & FWRITE == 0 {
        return Err(Errno::EINVAL);
    }
    if v.kind() != vfs::Kind::Regular {
        return Err(Errno::EINVAL);
    }
    // Open for writing is permission enough (FreeBSD checks the open).
    vfs::ops::setattr(s, v, &size_of_len(len)?, &vfs::Cred::root(), false)?;
    Ok(0)
}

/// `fsync(fd)` and `fdatasync(fd)`: the file's dirty pages and its
/// metadata go to the disk.
pub(super) fn fsync(s: &Sleepable, fd: u64) -> SysResult {
    let v = fd_vnode(s, fd, &crate::capsicum::rights::FSYNC)?;
    v.fsync(s)?;
    Ok(0)
}

/// `sync()`: starts writing every file system's dirty data.
pub(super) fn sync(s: &Sleepable) -> SysResult {
    for m in crate::fs::namespace().mounts() {
        let _ = m.fs().sync(s, false);
    }
    Ok(0)
}

/// An `nmount` option: its name and value.
type MountOption = (Vec<u8>, Vec<u8>);

/// The `nmount` options in an iovec of name and value pairs.
fn options(iov: u64, iovcnt: u64) -> Result<Vec<MountOption>, Errno> {
    let n = usize::try_from(iovcnt).map_err(|_| Errno::EINVAL)?;
    if n % 2 != 0 || n > 128 {
        return Err(Errno::EINVAL);
    }
    let mut out = Vec::new();
    for i in (0..n).step_by(2) {
        let read = |j: usize| -> Result<Vec<u8>, Errno> {
            let at = iov + (j * size_of::<abi::uio::Iovec>()) as u64;
            let e = UserPtr::<abi::uio::Iovec>::new(at).read()?;
            let len = usize::try_from(e.iov_len).map_err(|_| Errno::EINVAL)?;
            if len > 1024 {
                return Err(Errno::EINVAL);
            }
            let mut b = alloc::vec![0u8; len];
            if len > 0 {
                crate::uaccess::copy_in(&mut b, e.iov_base)?;
            }
            // Strings carry their NUL.
            if b.last() == Some(&0) {
                b.pop();
            }
            Ok(b)
        };
        out.push((read(i)?, read(i + 1)?));
    }
    Ok(out)
}

/// The value of option `name` among `opts`.
fn opt<'a>(opts: &'a [MountOption], name: &[u8]) -> Option<&'a [u8]> {
    opts.iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_slice())
}

/// The `MNT_*` flags the generic options among `opts` set or clear, in
/// order, on top of `flags` (FreeBSD's `vfs_donmount`).
fn option_flags(opts: &[MountOption], mut flags: u64) -> u64 {
    use abi::mount::*;
    for (name, _) in opts {
        let (set, clear) = match name.as_slice() {
            b"update" => (MNT_UPDATE, 0),
            b"async" => (MNT_ASYNC, 0),
            b"noasync" => (0, MNT_ASYNC),
            b"force" => (MNT_FORCE, 0),
            b"reload" => (MNT_RELOAD, 0),
            b"multilabel" => (MNT_MULTILABEL, 0),
            b"noatime" => (MNT_NOATIME, 0),
            b"atime" => (0, MNT_NOATIME),
            b"noclusterr" => (MNT_NOCLUSTERR, 0),
            b"clusterr" => (0, MNT_NOCLUSTERR),
            b"noclusterw" => (MNT_NOCLUSTERW, 0),
            b"clusterw" => (0, MNT_NOCLUSTERW),
            b"noexec" => (MNT_NOEXEC, 0),
            b"exec" => (0, MNT_NOEXEC),
            b"nosuid" => (MNT_NOSUID, 0),
            b"suid" => (0, MNT_NOSUID),
            b"nosymfollow" => (MNT_NOSYMFOLLOW, 0),
            b"symfollow" => (0, MNT_NOSYMFOLLOW),
            b"noro" | b"rw" => (0, MNT_RDONLY),
            b"ro" | b"rdonly" => (MNT_RDONLY, 0),
            b"suiddir" => (MNT_SUIDDIR, 0),
            b"sync" => (MNT_SYNCHRONOUS, 0),
            b"union" => (MNT_UNION, 0),
            _ => (0, 0),
        };
        flags = (flags | set) & !clear;
    }
    flags
}

/// `nmount(iov, iovcnt, flags)`: tmpfs (with `mode`, `uid`, and `gid`),
/// UFS (with `acls` or `nfsv4acls`), and msdosfs, with the generic flag
/// options. Mounting takes `PRIV_VFS_MOUNT` (`vfs.usermount` is 0).
pub(super) fn nmount(s: &Sleepable, iov: u64, iovcnt: u64, flags: u64) -> SysResult {
    let opts = options(iov, iovcnt)?;
    mount_opts(s, &opts, flags)
}

/// The file system types the old `mount(2)` takes, by the name it is
/// given (`vfs_byname`, `ffs` as UFS), and whether each has the old
/// interface (`vfs_cmount`).
const MOUNT_TYPES: &[(&[u8], bool)] = &[
    (b"ufs", true),
    (b"ffs", true),
    (b"msdosfs", true),
    (b"tmpfs", false),
    (b"devfs", false),
    (b"nullfs", false),
    (b"fdescfs", true),
    // `cd9660_cmount` (`struct iso_args`) is not served.
    (b"cd9660", false),
];

/// A string from user memory, as a mount option (`mount_argsu`): up to
/// `max` bytes with its NUL.
fn user_option(name: &[u8], at: u64, max: usize) -> Result<MountOption, Errno> {
    let v = crate::uaccess::copy_in_str_vec(at, max)?;
    Ok((name.to_vec(), v))
}

/// A boolean option: `name` if `on`, else `no` and `name`
/// (`mount_argb`, given the `no` form).
fn flag_option(on: bool, name: &[u8]) -> MountOption {
    let mut n = Vec::new();
    if !on {
        n.extend_from_slice(b"no");
    }
    n.extend_from_slice(name);
    (n, Vec::new())
}

/// The options `sys_mount` gives every file system: where, and the
/// flags it has options for.
fn push_common(opts: &mut Vec<MountOption>, fspath: MountOption, flags: u64) {
    use abi::mount::{MNT_NOEXEC, MNT_NOSUID, MNT_RDONLY};
    opts.push(fspath);
    opts.push(flag_option(flags & MNT_RDONLY != 0, b"ro"));
    opts.push(flag_option(flags & MNT_NOSUID == 0, b"suid"));
    opts.push(flag_option(flags & MNT_NOEXEC == 0, b"exec"));
}

/// `mount(type, path, flags, data)`, the old interface (`sys_mount`):
/// the file system's own arguments in `data` become `nmount` options
/// (`ffs_cmount`, `msdosfs_cmount`), for UFS and msdosfs; tmpfs and
/// devfs have no such arguments (`EOPNOTSUPP`), and a type there is no
/// file system for is `EINVAL`.
pub(super) fn mount(s: &Sleepable, ty: u64, path: u64, flags: u64, data: u64) -> SysResult {
    use abi::mount::{MFSNAMELEN, MNAMELEN, MNT_ROOTFS};
    // An `int`, widened with its sign; never `MNT_ROOTFS`.
    let flags = i64::from(int(flags)).cast_unsigned() & !MNT_ROOTFS;
    let (_, fstype) = user_option(b"fstype", ty, MFSNAMELEN)?;
    let cmount = MOUNT_TYPES
        .iter()
        .find(|(n, _)| *n == fstype.as_slice())
        .map(|&(_, c)| c)
        .ok_or(Errno::EINVAL)?;
    if !cmount {
        return Err(Errno::EOPNOTSUPP);
    }
    // A string that cannot be read fails the mount once the file
    // system's arguments are read (`kernel_mount`'s `ma->error`).
    let fspath = user_option(b"fspath", path, MNAMELEN);
    let mut opts = alloc::vec![(b"fstype".to_vec(), fstype.clone())];
    // fdescfs has no arguments (`fdesc_cmount`).
    if fstype == b"fdescfs" {
        push_common(&mut opts, fspath?, flags);
        return mount_opts(s, &opts, flags);
    }
    if data == 0 {
        return Err(Errno::EINVAL);
    }
    let path_max = abi::fcntl::PATH_MAX;
    if fstype == b"msdosfs" {
        use abi::mount::{
            MSDOSFSMNT_KICONV, MSDOSFSMNT_LONGNAME, MSDOSFSMNT_NOWIN95, MSDOSFSMNT_SHORTNAME,
        };
        let a = UserPtr::<abi::mount::MsdosfsArgs>::new(data).read()?;
        push_common(&mut opts, fspath?, flags);
        opts.push(user_option(b"from", a.fspec, path_max)?);
        opts.push((b"export".to_vec(), Vec::new()));
        for (name, v) in [
            (&b"uid"[..], i64::from(a.uid.cast_signed())),
            (b"gid", i64::from(a.gid.cast_signed())),
            (b"mask", i64::from(a.mask)),
            (b"dirmask", i64::from(a.dirmask)),
        ] {
            opts.push((name.to_vec(), alloc::format!("{v}").into_bytes()));
        }
        opts.push(flag_option(
            a.flags & MSDOSFSMNT_SHORTNAME != 0,
            b"shortname",
        ));
        opts.push(flag_option(a.flags & MSDOSFSMNT_LONGNAME != 0, b"longname"));
        opts.push(flag_option(a.flags & MSDOSFSMNT_NOWIN95 == 0, b"win95"));
        opts.push(flag_option(a.flags & MSDOSFSMNT_KICONV != 0, b"kiconv"));
        for (name, at) in [
            (&b"cs_win"[..], a.cs_win),
            (b"cs_dos", a.cs_dos),
            (b"cs_local", a.cs_local),
        ] {
            if at != 0 {
                opts.push(user_option(name, at, 32)?);
            }
        }
    } else {
        let a = UserPtr::<abi::mount::UfsArgs>::new(data).read()?;
        push_common(&mut opts, fspath?, flags);
        opts.push(user_option(b"from", a.fspec, path_max)?);
        opts.push((b"export".to_vec(), Vec::new()));
    }
    mount_opts(s, &opts, flags)
}

/// `vfs_donmount` with the options gathered: mounts, or with
/// `MNT_UPDATE` changes a mount.
fn mount_opts(s: &Sleepable, opts: &[MountOption], flags: u64) -> SysResult {
    let get = |name: &[u8]| {
        opts.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_slice())
    };
    let fstype = get(b"fstype").ok_or(Errno::EINVAL)?;
    // `ffs` is UFS's other name (`vfs_byname`); `chkdoreload` asks for it.
    let fstype: &[u8] = match fstype.strip_suffix(b"\0").unwrap_or(fstype) {
        b"ffs" => b"ufs",
        _ => fstype,
    };
    let fspath = get(b"fspath").ok_or(Errno::EINVAL)?;
    let flags = option_flags(opts, flags);
    let p = process()?;
    p.priv_check(crate::cred::Priv::VfsMount)?;
    // In a jail, only a file system marked for jails, with its
    // `allow.mount.<fs>` (`vfs_domount_first`'s `VFCF_JAIL` and
    // `vfc_prison_flag`).
    if p.cred().jailed() && flags & abi::mount::MNT_UPDATE == 0 {
        let name = fstype.strip_suffix(b"\0").unwrap_or(fstype);
        let flag = crate::prison::MOUNT_NAMES
            .iter()
            .find(|(n, _)| n.as_bytes() == name)
            .map(|&(_, f)| f);
        match flag {
            Some(f) if p.cred().allows(f) => {}
            _ => return Err(Errno::EPERM),
        }
    }
    let covered = crate::fs::lookup(s, &p, At::Cwd, fspath, Walk::FOLLOW)?;
    // A directory, or a regular file for a type that mounts on files
    // (nullfs, `VFCF_FILEMOUNT`; `vfs_domount_first`).
    let file_mount = fstype == b"nullfs" && covered.kind() == vfs::Kind::Regular;
    if !covered.is_dir() && !file_mount {
        return Err(Errno::ENOTDIR);
    }
    let devfs = fstype.strip_suffix(b"\0").unwrap_or(fstype) == b"devfs";
    let rsnum = if devfs {
        devfs_ruleset(&p, get(b"ruleset"), get(b"export").is_some())?
    } else {
        0
    };
    if flags & abi::mount::MNT_UPDATE != 0 {
        match fstype {
            // Updates only export, which is not kept (`nullfs_mount`);
            // fdescfs takes none (`fdesc_mount`).
            b"nullfs" if covered.is_mount_root() && get(b"export").is_some() => return Ok(0),
            b"nullfs" | b"fdescfs" if covered.is_mount_root() => return Err(Errno::EOPNOTSUPP),
            // Always read-only, on the same device (`cd9660_mount`).
            b"cd9660" if covered.is_mount_root() && get(b"export").is_none() => {
                let from = get(b"from").ok_or(Errno::EINVAL)?;
                let disk = disk_at(s, &p, from)?;
                let same = covered
                    .mount()
                    .fs()
                    .as_any()
                    .downcast_ref::<crate::fs::cd9660::Cd9660Fs>()
                    .is_some_and(|fs| fs.disk().name() == disk.name());
                if !same {
                    return Err(Errno::EINVAL);
                }
                let force = flags & abi::mount::MNT_FORCE != 0;
                return update(s, &covered, fstype, flags | abi::mount::MNT_RDONLY, force);
            }
            b"cd9660" if covered.is_mount_root() => return Ok(0),
            _ => {}
        }
        let force = flags & abi::mount::MNT_FORCE != 0 || get(b"force").is_some();
        let r = update(s, &covered, fstype, flags, force)?;
        // `devfs_mount`'s update: a new ruleset, applied at once.
        if let Some(fs) = covered
            .mount()
            .fs()
            .as_any()
            .downcast_ref::<crate::fs::devfs::DevFs>()
            && rsnum != 0
        {
            fs.set_ruleset(rsnum);
        }
        return Ok(r);
    }
    let num = |name: &[u8], default: u32| -> Result<u32, Errno> {
        get(name).map_or(Ok(default), |v| {
            let t = core::str::from_utf8(v).map_err(|_| Errno::EINVAL)?;
            let (digits, radix) = t
                .strip_prefix('0')
                .filter(|r| !r.is_empty())
                .map_or((t, 10), |r| (r, 8));
            u32::from_str_radix(digits, radix).map_err(|_| Errno::EINVAL)
        })
    };
    let m = match fstype {
        b"tmpfs" => {
            let a = covered.attr(s)?;
            // `tmpfs_mount`: "%ho" for the mode, "%d" for the owner.
            let mode = match get(b"mode") {
                None => u32::from(a.mode),
                Some(v) => core::str::from_utf8(v)
                    .ok()
                    .and_then(|t| u32::from_str_radix(t, 8).ok())
                    .ok_or(Errno::EINVAL)?,
            };
            let uid = num(b"uid", a.uid)?;
            let gid = num(b"gid", a.gid)?;
            // `vfs_getopt_size`: a number, then `k`, `m`, `g` or `t`; one
            // it cannot take (a negative one, say) is no limit, as none is
            // (`tmpfs_mount` sets `size_max` to 0).
            let size = get(b"size")
                .and_then(|v| core::str::from_utf8(v).ok())
                .and_then(|t| {
                    let digits = t.trim_end_matches(|c: char| c.is_ascii_alphabetic());
                    let shift = match &t[digits.len()..] {
                        "" => 0,
                        "k" | "K" => 10,
                        "m" | "M" => 20,
                        "g" | "G" => 30,
                        "t" | "T" => 40,
                        _ => return None,
                    };
                    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
                })
                .unwrap_or(0);
            vfs::Mount::new(
                vfs::MountInfo {
                    type_name: "tmpfs",
                    flags: abi::mount::MNT_LOCAL | flags,
                    from: b"tmpfs".to_vec(),
                    io_size: 4096,
                },
                Box::new(vfs::tmpfs::TmpFs::with_size(
                    u16::try_from(mode & 0o7777).unwrap_or(0o755),
                    uid,
                    gid,
                    crate::mm::space::page_ops(),
                    size,
                )),
            )
        }
        b"ufs" => {
            let from = get(b"from").ok_or(Errno::EINVAL)?;
            let disk = disk_at(s, &p, from)?;
            let read_only = flags & abi::mount::MNT_RDONLY != 0;
            let force = flags & abi::mount::MNT_FORCE != 0 || get(b"force").is_some();
            let on = crate::fs::namespace().path_of(s, &covered, &crate::fs::root())?;
            let fs = crate::fs::ufs::UfsFs::mount(s, disk, &on, read_only, force)?;
            // `acls` and `nfsv4acls` are UFS's own options (`ffs_mount`),
            // and exclusive; the superblock's `FS_ACLS` (`tunefs -a`) turns
            // POSIX.1e ACLs on too (`ffs_mountfs`). NFSv4 ACLs are not
            // kept (docs/compat-deviations.md), so a file system that asks
            // for them is not mounted rather than mounted without them.
            let sb = fs.sb_flags();
            let nfs4 = get(b"nfsv4acls").is_some() || sb & ufs::sb::FS_NFS4ACLS != 0;
            let posix = get(b"acls").is_some() || sb & ufs::sb::FS_ACLS != 0;
            if nfs4 && posix {
                return Err(Errno::EINVAL);
            }
            if nfs4 {
                return Err(Errno::EOPNOTSUPP);
            }
            let acls = if posix { abi::mount::MNT_ACLS } else { 0 };
            // Soft updates follow the file system's flag, as on FreeBSD.
            let softdep = if fs.soft_updates() {
                abi::mount::MNT_SOFTDEP
            } else {
                0
            } | if fs.journaled() {
                abi::mount::MNT_SUJ
            } else {
                0
            };
            vfs::Mount::new(
                vfs::MountInfo {
                    type_name: "ufs",
                    flags: abi::mount::MNT_LOCAL
                        | (flags
                            & !(abi::mount::MNT_SOFTDEP
                                | abi::mount::MNT_SUJ
                                | abi::mount::MNT_ACLS))
                        | softdep
                        | acls,
                    from: from.strip_suffix(b"\0").unwrap_or(from).to_vec(),
                    io_size: fs.block_size(),
                },
                Box::new(fs),
            )
        }
        b"msdosfs" => {
            let from = get(b"from").ok_or(Errno::EINVAL)?;
            let disk = disk_at(s, &p, from)?;
            let read_only = flags & abi::mount::MNT_RDONLY != 0;
            // mount_msdosfs passes these in decimal (FreeBSD's
            // `vfs_scanopt("%d")`).
            let dec = |name: &[u8], default: u32| -> Result<u32, Errno> {
                get(name).map_or(Ok(default), |v| {
                    let v = v.strip_suffix(b"\0").unwrap_or(v);
                    core::str::from_utf8(v)
                        .ok()
                        .and_then(|t| t.parse::<i64>().ok())
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or(Errno::EINVAL)
                })
            };
            let d = crate::fs::msdosfs::Opts::default();
            let perm = |v: u32| u16::try_from(v & 0o7777).unwrap_or(0);
            let opts = crate::fs::msdosfs::Opts {
                uid: dec(b"uid", d.uid)?,
                gid: dec(b"gid", d.gid)?,
                mask: perm(dec(b"mask", u32::from(d.mask))?),
                dirmask: perm(dec(b"dirmask", u32::from(d.dirmask))?),
                shortname: [&b"shortname"[..], b"shortnames", b"nowin95"]
                    .iter()
                    .any(|o| get(o).is_some()),
            };
            let fs = crate::fs::msdosfs::MsdosFs::mount(s, disk, read_only, opts)?;
            vfs::Mount::new(
                vfs::MountInfo {
                    type_name: "msdosfs",
                    flags: abi::mount::MNT_LOCAL | flags,
                    from: from.strip_suffix(b"\0").unwrap_or(from).to_vec(),
                    io_size: fs.cluster_size(),
                },
                Box::new(fs),
            )
        }
        b"devfs" => vfs::Mount::new(
            vfs::MountInfo {
                type_name: "devfs",
                flags: abi::mount::MNT_LOCAL | flags,
                from: b"devfs".to_vec(),
                io_size: 512,
            },
            Box::new(crate::fs::devfs::DevFs::new(rsnum)),
        ),
        b"nullfs" => null_mount(s, &p, &covered, opts, flags)?,
        b"fdescfs" => {
            // `fdesc_mount`: its own options, and never `MNT_LOCAL` (for
            // `fts`).
            let opts = crate::fs::fdescfs::Opts {
                linrdlnk: get(b"linrdlnk").is_some(),
                rdlnk: get(b"rdlnk").is_some(),
                nodup: get(b"nodup").is_some(),
            };
            vfs::Mount::new(
                vfs::MountInfo {
                    type_name: "fdescfs",
                    flags: flags & !abi::mount::MNT_LOCAL,
                    from: b"fdescfs".to_vec(),
                    io_size: 512,
                },
                Box::new(crate::fs::fdescfs::FdescFs::new(opts)),
            )
        }
        b"cd9660" => {
            let from = get(b"from").ok_or(Errno::EINVAL)?;
            let disk = disk_at(s, &p, from)?;
            let iso = cd9660_opts(opts);
            let fs = crate::fs::cd9660::Cd9660Fs::mount(s, disk, &iso)?;
            let m = vfs::Mount::new(
                vfs::MountInfo {
                    type_name: "cd9660",
                    // Read-only whatever was asked (`cd9660_mount`).
                    flags: abi::mount::MNT_LOCAL | abi::mount::MNT_RDONLY | flags,
                    from: from.strip_suffix(b"\0").unwrap_or(from).to_vec(),
                    io_size: fs.block_size(),
                },
                Box::new(fs),
            );
            if let Some(fs) = m
                .fs()
                .as_any()
                .downcast_ref::<crate::fs::cd9660::Cd9660Fs>()
            {
                fs.set_mount(&m);
            }
            m
        }
        _ => return Err(Errno::ENODEV),
    };
    let on = crate::fs::namespace().path_of(s, &covered, &crate::fs::root())?;
    if let Err(e) = crate::fs::namespace().mount(s, covered, Arc::clone(&m), &on) {
        // A nullfs let go of the mount below.
        if let Some(n) = m.fs().as_any().downcast_ref::<vfs::nullfs::NullFs>() {
            n.detach();
        }
        return Err(e);
    }
    Ok(0)
}

/// A nullfs over `from` (or mount_nullfs's `target`) for mounting on
/// `covered` (FreeBSD's `nullfs_mount`): a directory over a directory or
/// a file over a file, not the vnode of another nullfs over the same one
/// (`EDEADLK`), with `cache` unless `nocache`, and sockets bound below
/// unless `nounixbypass`.
fn null_mount(
    s: &Sleepable,
    p: &crate::proc::Process,
    covered: &Arc<vfs::Vnode>,
    opts: &[MountOption],
    flags: u64,
) -> Result<Arc<vfs::Mount>, Errno> {
    let get = |name: &[u8]| opt(opts, name);
    let target = get(b"from")
        .or_else(|| get(b"target"))
        .ok_or(Errno::EINVAL)?;
    let target = target.strip_suffix(b"\0").unwrap_or(target);
    if target.is_empty() {
        return Err(Errno::EINVAL);
    }
    let lower = crate::fs::lookup(s, p, At::Cwd, target, Walk::FOLLOW)?;
    if covered.lower().is_some_and(|l| Arc::ptr_eq(l, &lower)) {
        return Err(Errno::EDEADLK);
    }
    if !matches!(lower.kind(), vfs::Kind::Directory | vfs::Kind::Regular)
        || lower.kind() != covered.kind()
    {
        return Err(Errno::EINVAL);
    }
    let opts = vfs::nullfs::Options {
        cache: get(b"cache").is_some() || get(b"nocache").is_none(),
        unp_bypass: get(b"unixbypass").is_some() || get(b"nounixbypass").is_none(),
    };
    let fs = vfs::nullfs::NullFs::new(&lower, opts)?;
    let below = lower.mount();
    let m = vfs::Mount::new(
        vfs::MountInfo {
            type_name: "nullfs",
            flags: (below.flags() & abi::mount::MNT_LOCAL) | (flags & !abi::mount::MNT_LOCAL),
            from: target.to_vec(),
            io_size: below.info().io_size,
        },
        Box::new(fs),
    );
    m.fs()
        .as_any()
        .downcast_ref::<vfs::nullfs::NullFs>()
        .ok_or(Errno::EINVAL)?
        .attach(&m)?;
    Ok(m)
}

/// mount_cd9660's options (`iso_mountfs`), numbers as `vfs_scanopt("%d")`
/// reads them. `kiconv` is ignored, as by a FreeBSD kernel without
/// `cd9660_iconv`.
fn cd9660_opts(opts: &[MountOption]) -> cd9660::Options {
    let get = |name: &[u8]| opt(opts, name);
    let int = |name: &[u8]| -> Option<i64> {
        let v = get(name)?;
        let v = v.strip_suffix(b"\0").unwrap_or(v);
        let t = core::str::from_utf8(v).ok()?.trim_start();
        let (neg, t) = match t.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, t.strip_prefix('+').unwrap_or(t)),
        };
        let digits = t.bytes().take_while(u8::is_ascii_digit).count();
        let n: i64 = t.get(..digits)?.parse().ok()?;
        Some(if neg { -n } else { n })
    };
    let to32 = |n: i64| u32::from_ne_bytes(i32::try_from(n).unwrap_or(0).to_ne_bytes());
    cd9660::Options {
        norrip: get(b"norrip").is_some(),
        gens: get(b"gens").is_some(),
        extatt: get(b"extatt").is_some(),
        nojoliet: get(b"nojoliet").is_some(),
        brokenjoliet: get(b"brokenjoliet").is_some(),
        uid: int(b"uid").map(to32),
        gid: int(b"gid").map(to32),
        mask: int(b"mask").map(to32),
        dirmask: int(b"dirmask").map(to32),
        ssector: int(b"ssector")
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0),
    }
}

/// `nmount` with `MNT_UPDATE`: the mount whose root `v` is goes
/// read-only or read-write (FreeBSD's `vfs_domount_update`), after
/// reading its metadata from the disk again first with `MNT_RELOAD`,
/// which only a read-only mount takes (fsck repaired it under the mount).
/// Soft updates show (`MNT_SOFTDEP`), and their journal (`MNT_SUJ`), only
/// while a UFS mount is read-write.
fn update(s: &Sleepable, v: &Arc<vfs::Vnode>, fstype: &[u8], flags: u64, force: bool) -> SysResult {
    use abi::mount::{MNT_RDONLY, MNT_RELOAD, MNT_SOFTDEP, MNT_SUJ};
    if !v.is_mount_root() {
        return Err(Errno::EINVAL);
    }
    let m = v.mount();
    if fstype.strip_suffix(b"\0").unwrap_or(fstype) != m.type_name().as_bytes() {
        return Err(Errno::EOPNOTSUPP);
    }
    if flags & MNT_RELOAD != 0 {
        if m.flags() & MNT_RDONLY == 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        m.fs().reload(s)?;
    }
    m.update(s, MNT_RDONLY | abi::mount::MNT_UPDATEMASK, flags, force)?;
    if let Some(fs) = m.fs().as_any().downcast_ref::<crate::fs::ufs::UfsFs>() {
        let softdep = if fs.soft_updates() { MNT_SOFTDEP } else { 0 }
            | if fs.journaled() { MNT_SUJ } else { 0 };
        m.update(s, MNT_SOFTDEP | MNT_SUJ, softdep, false)?;
    }
    Ok(0)
}

/// A devfs mount's ruleset (`devfs_mount`): the `ruleset` option, read
/// as `%d` from 0 to 65535; in a jail, the jail's (and only that one may
/// be asked for). `export` is not supported.
fn devfs_ruleset(p: &crate::proc::Process, opt: Option<&[u8]>, export: bool) -> Result<u16, Errno> {
    if export {
        return Err(Errno::EOPNOTSUPP);
    }
    let asked = match opt {
        None => 0,
        Some(v) => {
            // `sscanf("%d")`: spaces, a sign, digits; the rest is ignored.
            let t = v.trim_ascii_start();
            let (neg, t) = match t.first() {
                Some(b'-') => (true, &t[1..]),
                Some(b'+') => (false, &t[1..]),
                _ => (false, t),
            };
            let digits = t.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits == 0 {
                return Err(Errno::EINVAL);
            }
            let n = t[..digits].iter().fold(0i64, |n, &d| {
                n.saturating_mul(10).saturating_add(i64::from(d - b'0'))
            });
            u16::try_from(if neg { -n } else { n }).map_err(|_| Errno::EINVAL)?
        }
    };
    if !p.cred().jailed() {
        return Ok(asked);
    }
    let own = u16::try_from(crate::prison::current().settings().devfs_ruleset).unwrap_or(0);
    if asked != 0 && asked != own {
        return Err(Errno::EPERM);
    }
    Ok(own)
}

/// The disk device node at `path` (a mount's `from`): its name in devfs
/// is the disk's.
fn disk_at(
    s: &Sleepable,
    p: &crate::proc::Process,
    path: &[u8],
) -> Result<Arc<storage::Disk>, Errno> {
    let path = path.strip_suffix(b"\0").unwrap_or(path);
    let v = crate::fs::lookup(s, p, At::Cwd, path, Walk::FOLLOW)?;
    if v.kind() != vfs::Kind::CharDevice {
        return Err(Errno::ENOTBLK);
    }
    // Its name under /dev: `vtbd0p2`, or an alias such as `gpt/rootfs0`.
    let name = match path.strip_prefix(b"/dev/") {
        Some(rest) => rest,
        None => path.rsplit(|&c| c == b'/').next().unwrap_or(path),
    };
    let name = core::str::from_utf8(name).map_err(|_| Errno::ENXIO)?;
    storage::find(name).ok_or(Errno::ENXIO)
}

/// `unmount(path, flags)`.
/// With `MNT_BYFSID` the path is `FSID:<val0>:<val1>`, a mount's
/// `f_fsid` (what `umount(8)` passes).
pub(super) fn unmount(s: &Sleepable, path_ptr: u64, flags: u64) -> SysResult {
    let p = process()?;
    if !p.cred().allows(security::allow::MOUNT) {
        return Err(Errno::EPERM);
    }
    p.priv_check(crate::cred::Priv::VfsUnmount)?;
    // A space set aside may still hold a file of it.
    crate::mm::space::AddressSpace::reap(s);
    user_path!(path = path_ptr);
    let force = flags & abi::mount::MNT_FORCE != 0;
    let m = if flags & abi::mount::MNT_BYFSID != 0 {
        let want = parse_fsid(path).ok_or(Errno::EINVAL)?;
        crate::fs::namespace()
            .mounts()
            .into_iter()
            .find(|m| super::path::fsid(m) == want)
            .ok_or(Errno::ENOENT)?
    } else {
        // `kern_unmount` finds the mount by its name, so a path that is
        // not there is `EINVAL` too, as a path that is no mount point.
        let v = crate::fs::lookup(s, &p, At::Cwd, path, Walk::FOLLOW)
            .map_err(|e| if e == Errno::ENOENT { Errno::EINVAL } else { e })?;
        if !v.is_mount_root() {
            return Err(Errno::EINVAL);
        }
        Arc::clone(v.mount())
    };
    crate::fs::namespace().unmount(s, &m, force)?;
    Ok(0)
}

/// `FSID:<a>:<b>` (FreeBSD's `sscanf("FSID:%d:%d")`).
fn parse_fsid(path: &[u8]) -> Option<[i32; 2]> {
    let rest = core::str::from_utf8(path.strip_prefix(b"FSID:")?).ok()?;
    let (a, b) = rest.split_once(':')?;
    Some([a.parse().ok()?, b.parse().ok()?])
}
