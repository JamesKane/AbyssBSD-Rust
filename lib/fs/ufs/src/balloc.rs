// SPDX-License-Identifier: BSD-2-Clause
//! Giving files blocks and taking them back: `balloc` and `truncate`
//! (FreeBSD's `ffs_balloc_ufs2` and `ffs_truncate`, without soft
//! updates), and writing inodes.
//!
//! Without soft updates, write ordering follows FreeBSD's UFS without
//! them: a new indirect block is zeroed on the disk before anything points
//! to it, and a truncated inode is written before its blocks are freed, so
//! a crash leaves at worst leaked blocks for fsck to reclaim.
//!
//! With them, every new pointer is placed with the tracker (waiting for
//! the block's group and contents), and a truncation's frees wait for the
//! inode (and any indirect block kept) to go out with the pointers gone;
//! a file whose inode never reached the disk is emptied at once.

use alloc::vec::Vec;

use crate::allocate::{Reserve, Summary};
use crate::inode::Inode;
use crate::softdep::{Slot, Work};
use crate::{
    BlockIo, Error, Fill, Mode, NDADDR, NDIRECT, NIADDR, Ufs, count32, idx, idx64, int64, ix64,
    len64,
};

/// 512-byte units (`DEV_BSIZE`), which `di_blocks` counts.
const DEV_BSIZE: u64 = 512;

/// What a caller's page cache takes on in place of the disk when
/// [`Ufs::balloc_new`] gives a file space.
///
/// The caller applies it **whether or not the call that filled it
/// succeeded**: a call can grow the file's old last fragment, into a new
/// place, and then find no space for the block it was asked for. The inode
/// has the grown block from then on, and a later call says nothing more of
/// it (FreeBSD's `ffs_realloccg` moves the buffer then and there).
#[derive(Debug, Default)]
pub struct NewSpace {
    /// File byte ranges of new blocks, which read as zeros.
    pub zeroed: Vec<(u64, u64)>,
    /// Fragments grown in place or moved, whose old contents the caller
    /// carries over.
    pub moved: Vec<Moved>,
    /// File byte ranges inside blocks the file keeps that must read as
    /// zeros from now on ([`Ufs::truncate_new`]: the rest of a block past
    /// a new end, the part of an old last block a longer file now
    /// reaches). The caller zeroes them in its page cache and writes them
    /// later, leaving the other bytes of those pages as they are.
    pub cleared: Vec<(u64, u64)>,
}

/// A fragment grown or moved: the file's bytes `at..at + len` are now
/// allocated, the first `old_len` of them as they were at disk byte
/// `from`, the rest zeros.
#[derive(Debug, Clone, Copy)]
pub struct Moved {
    pub at: u64,
    pub len: u64,
    pub from: u64,
    pub old_len: u64,
}

impl<B: BlockIo> Ufs<B> {
    /// Writes inode `ino` (FreeBSD's `ffs_update`): copies it into its
    /// block, which goes out as `mode` says. With soft updates the copy is
    /// what its waits wait for.
    pub fn write_inode(&self, cx: &B::Cx, ino: u32, ip: &Inode, mode: Mode) -> Result<(), Error> {
        let sb = &self.sb;
        let (block, within) = sb.inode_location(ino);
        let bytes = match self.journal_stamp(ino) {
            // The journal's file, whoever writes it, says which mount's
            // records it holds.
            Some(modrev) => {
                let mut ip = ip.clone();
                ip.raw[crate::journal::MODREV].copy_from_slice(&modrev.to_le_bytes());
                ip.encode(sb)
            }
            None => ip.encode(sb),
        };
        self.io
            .modify(cx, block, idx(sb.bsize), Fill::Read, mode, &mut |b| {
                b[within..within + crate::inode::SIZE].copy_from_slice(&bytes);
                self.soft(cx, |d| d.inode_copied(ino));
            })
    }

    /// The indirection level (0 single, 1 double, 2 triple) reaching file
    /// block `lbn` (past the direct ones), and the index at each level
    /// from the top (FreeBSD's `ufs_getlbns`).
    fn indir_path(&self, lbn: u64) -> Result<(usize, [usize; NIADDR]), Error> {
        let nindir = u64::from(self.sb.nindir);
        let mut rest = lbn - NDADDR;
        let mut span = 1u64;
        for level in 0..NIADDR {
            span = span.saturating_mul(nindir);
            if rest < span {
                let mut idx = [0; NIADDR];
                let mut per = span;
                for slot in idx.iter_mut().take(level + 1) {
                    per /= nindir;
                    *slot = usize::try_from(rest / per).map_err(|_| Error::TooBig)?;
                    rest %= per;
                }
                return Ok((level, idx));
            }
            rest -= span;
        }
        Err(Error::TooBig)
    }

    /// Entry `i` of the indirect block at fragment `blk`.
    fn ind_get(&self, cx: &B::Cx, blk: u64, i: usize) -> Result<u64, Error> {
        let sb = &self.sb;
        let mut v = 0;
        self.io
            .read(cx, blk * u64::from(sb.fsize), idx(sb.bsize), &mut |b| {
                v = u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
            })?;
        if v >= sb.size {
            return Err(Error::Corrupt("block address"));
        }
        Ok(v)
    }

    /// Points entry `i` of the indirect block at fragment `blk` at new
    /// block `v` (a delayed write; with soft updates, the pointer waits).
    fn ind_set(&self, cx: &B::Cx, blk: u64, i: usize, v: u64) -> Result<(), Error> {
        let sb = &self.sb;
        let at = blk * u64::from(sb.fsize);
        self.io
            .modify(cx, at, idx(sb.bsize), Fill::Read, Mode::Delayed, &mut |b| {
                b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                self.soft(cx, |d| {
                    d.indirect(at);
                    d.place(v, Slot::Indirect { at, index: i }, 0, 0, None);
                });
            })
    }

    /// Places new block `new` at inode `ino`'s slot `index`, with the
    /// tracker.
    fn place_direct(
        &self,
        cx: &B::Cx,
        ino: u32,
        index: usize,
        new: u64,
        old: (u64, u64),
        free_old: Option<(u64, u64)>,
    ) {
        self.soft(cx, |d| {
            d.place(new, Slot::Inode { ino, index }, old.0, old.1, free_old);
        });
    }

    /// A new indirect block, zeroed (on the disk now, before anything
    /// points to it; with soft updates, the pointers to it wait).
    #[allow(clippy::too_many_arguments)]
    fn new_indirect(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        lbn: i64,
        pref: u64,
        reserve: Reserve,
    ) -> Result<u64, Error> {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let nb = self.alloc(cx, sum, ino, lbn, pref, bsize, reserve)?;
        ip.blocks += bsize / DEV_BSIZE;
        let at = nb * u64::from(sb.fsize);
        self.io.modify(
            cx,
            at,
            idx(sb.bsize),
            Fill::Zero,
            self.ordered(),
            &mut |_| {
                self.soft(cx, |d| {
                    d.indirect(at);
                    d.contents(nb, at);
                });
            },
        )?;
        Ok(nb)
    }

    /// The first file block the indirect blocks of `level` (0 single)
    /// map.
    pub(crate) fn indir_first(&self, level: usize) -> u64 {
        let nindir = u64::from(self.sb.nindir);
        let mut first = NDADDR;
        let mut span = nindir;
        for _ in 0..level {
            first += span;
            span = span.saturating_mul(nindir);
        }
        first
    }

    /// Zeroes `len` bytes of new space at byte `at` on the disk.
    fn zero_data(&self, cx: &B::Cx, at: u64, len: u64) -> Result<(), Error> {
        if len == 0 {
            return Ok(());
        }
        let zeros = alloc::vec![0u8; idx64(len)];
        self.io.write_data(cx, at, &zeros)
    }

    /// Gives file `ino` the disk space for bytes `[offset, offset + len)`,
    /// which lie in one block (FreeBSD's `ffs_balloc_ufs2`), returning
    /// that block's fragment address. New space is zeroed on the disk
    /// unless `clear` is false (the caller overwrites all of it, as
    /// FreeBSD's callers without `BA_CLRBUF`). `metadata` says the file is
    /// a directory, whose blocks go through the metadata cache. The caller
    /// sets the size afterwards and writes the inode.
    #[allow(clippy::too_many_arguments)]
    pub fn balloc(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        offset: u64,
        len: u64,
        reserve: Reserve,
        clear: bool,
        metadata: bool,
    ) -> Result<u64, Error> {
        self.balloc_in(
            cx, sum, ino, ip, offset, len, reserve, clear, metadata, None,
        )
    }

    /// As [`Self::balloc`] for a regular file whose caller clears new
    /// space in memory, as FreeBSD clears a buffer (`vfs_bio_clrbuf`)
    /// rather than the disk: a newly allocated block is not zeroed here,
    /// and its byte range in the file goes into `new`. The caller writes
    /// all of it, zeros where it has nothing else, before the pointer to
    /// it may reach the disk (soft updates wait for every byte of new
    /// space). A fragment grown in place or moved is neither copied nor
    /// zeroed on the disk either: it goes into `new` too, with where its
    /// old contents are, for the caller to carry over in memory (FreeBSD
    /// moves the buffer, `ffs_realloccg`).
    #[allow(clippy::too_many_arguments)]
    pub fn balloc_new(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        offset: u64,
        len: u64,
        reserve: Reserve,
        new: &mut NewSpace,
    ) -> Result<u64, Error> {
        self.balloc_in(
            cx,
            sum,
            ino,
            ip,
            offset,
            len,
            reserve,
            false,
            false,
            Some(new),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn balloc_in(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        offset: u64,
        len: u64,
        reserve: Reserve,
        clear: bool,
        metadata: bool,
        mut new_space: Option<&mut NewSpace>,
    ) -> Result<u64, Error> {
        let sb = &self.sb;
        let _op = self.op(cx);
        // The caller's memory takes over grown and moved fragments.
        let carried = new_space.is_some() && !metadata;
        let bsize = u64::from(sb.bsize);
        let fsize = u64::from(sb.fsize);
        let lbn = offset / bsize;
        let size = offset % bsize + len;
        if size > bsize || len == 0 {
            return Err(Error::Corrupt("balloc across blocks"));
        }
        if offset + len > sb.maxfilesize {
            return Err(Error::TooBig);
        }
        // A fragment at the old end grows to a whole block first, if the
        // file now reaches past it.
        let lastlbn = ip.size / bsize;
        if lastlbn < NDADDR && lastlbn < lbn {
            let nb = lastlbn;
            let osize = u64::from(sb.block_size(ip.size, nb));
            if osize < bsize && osize > 0 && ip.db[idx64(nb)] != 0 {
                let pref = self.blkpref(sum, ino, ip, nb, int64(nb), prev_db(ip, nb));
                let old = ip.db[idx64(nb)];
                let (new, free_old) = self.realloccg(
                    cx,
                    sum,
                    ino,
                    int64(nb),
                    old,
                    pref,
                    osize,
                    bsize,
                    reserve,
                    metadata,
                    carried,
                )?;
                if let Some(v) = new_space.as_deref_mut().filter(|_| carried) {
                    v.moved.push(Moved {
                        at: nb * bsize,
                        len: bsize,
                        from: old * fsize,
                        old_len: osize,
                    });
                }
                ip.blocks += (bsize - osize) / DEV_BSIZE;
                ip.db[idx64(nb)] = new;
                ip.size = (nb + 1) * bsize;
                self.place_direct(cx, ino, idx64(nb), new, (old, osize), free_old);
                if metadata {
                    self.soft(cx, |d| d.dir_block(ino, nb, new, Some(old)));
                }
            }
        }
        if lbn < NDADDR {
            let i = idx64(lbn);
            let nb = ip.db[i];
            if nb != 0 && ip.size >= (lbn + 1) * bsize {
                return Ok(nb);
            }
            if nb != 0 {
                let osize = sb.fragroundup(ip.size % bsize);
                let nsize = sb.fragroundup(size);
                if nsize <= osize {
                    return Ok(nb);
                }
                let pref = self.blkpref(sum, ino, ip, lbn, int64(lbn), prev_db(ip, lbn));
                let (new, free_old) = self.realloccg(
                    cx,
                    sum,
                    ino,
                    int64(lbn),
                    nb,
                    pref,
                    osize,
                    nsize,
                    reserve,
                    metadata,
                    carried,
                )?;
                if let Some(v) = new_space.as_deref_mut().filter(|_| carried) {
                    v.moved.push(Moved {
                        at: lbn * bsize,
                        len: nsize,
                        from: nb * fsize,
                        old_len: osize,
                    });
                }
                ip.blocks += (nsize - osize) / DEV_BSIZE;
                ip.db[i] = new;
                self.place_direct(cx, ino, i, new, (nb, osize), free_old);
                if metadata {
                    self.soft(cx, |d| d.dir_block(ino, lbn, new, Some(nb)));
                }
                return Ok(new);
            }
            let nsize = if ip.size < (lbn + 1) * bsize {
                sb.fragroundup(size)
            } else {
                bsize
            };
            let pref = self.blkpref(sum, ino, ip, lbn, int64(lbn), prev_db(ip, lbn));
            let new = self.alloc(cx, sum, ino, int64(lbn), pref, nsize, reserve)?;
            ip.blocks += nsize / DEV_BSIZE;
            ip.db[i] = new;
            self.place_direct(cx, ino, i, new, (0, 0), None);
            if metadata {
                self.soft(cx, |d| d.dir_block(ino, lbn, new, None));
            }
            if clear && !metadata {
                self.zero_data(cx, new * fsize, nsize)?;
            } else if let Some(v) = new_space.as_deref_mut() {
                v.zeroed.push((lbn * bsize, nsize));
            }
            return Ok(new);
        }
        // Through the indirect blocks, making missing ones on the way; if
        // the data block cannot be had, those go again (FreeBSD's `fail:`).
        let mut fresh = Vec::new();
        let r = self.balloc_indirect(
            cx, sum, ino, ip, lbn, reserve, clear, metadata, &mut fresh, new_space,
        );
        if r.is_err() && !fresh.is_empty() {
            self.unwind_indirects(cx, sum, ino, ip, &fresh);
        }
        r
    }

    /// The indirect part of [`Self::balloc`]: new indirect blocks go into
    /// `fresh`, with where they are pointed to from (an indirect block and
    /// entry, or the inode's root of that level).
    #[allow(clippy::too_many_arguments)]
    fn balloc_indirect(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        lbn: u64,
        reserve: Reserve,
        clear: bool,
        metadata: bool,
        fresh: &mut Vec<(u64, Pointer)>,
        new_space: Option<&mut NewSpace>,
    ) -> Result<u64, Error> {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let fsize = u64::from(sb.fsize);
        let (level, idx) = self.indir_path(lbn)?;
        let mut pref = 0;
        let mut blk = ip.ib[level];
        // As the journal numbers indirect blocks (FreeBSD's
        // `ufs_getlbns`): minus the first block one maps, minus its
        // height over the data.
        let nindir = u64::from(sb.nindir);
        let mut first = self.indir_first(level);
        let mut span = nindir.pow(count32(level));
        if blk == 0 {
            let p = self.blkpref(sum, ino, ip, lbn, -(ix64(level)) - 1, 0);
            let at = -int64(first) - ix64(level);
            blk = self.new_indirect(cx, sum, ino, ip, at, p, reserve)?;
            pref = blk + u64::from(sb.frag);
            ip.ib[level] = blk;
            self.place_direct(cx, ino, NDIRECT + level, blk, (0, 0), None);
            fresh.push((blk, Pointer::Root(level)));
        }
        for (depth, &at) in idx.iter().enumerate().take(level) {
            first += len64(at) * span;
            span /= nindir;
            let next = self.ind_get(cx, blk, at)?;
            if next != 0 {
                blk = next;
                continue;
            }
            if pref == 0 {
                pref = self.blkpref(sum, ino, ip, lbn, ix64(depth) - ix64(level) - 1, 0);
            }
            let height = ix64(level) - ix64(depth) - 1;
            let nb = self.new_indirect(cx, sum, ino, ip, -int64(first) - height, pref, reserve)?;
            pref = nb + u64::from(sb.frag);
            self.ind_set(cx, blk, idx[depth], nb)?;
            fresh.push((nb, Pointer::Entry(blk, idx[depth])));
            blk = nb;
        }
        let slot = idx[level];
        let nb = self.ind_get(cx, blk, slot)?;
        if nb != 0 {
            return Ok(nb);
        }
        if pref == 0 || (lbn > NDADDR && sb.metaspace != 0) {
            let prev = if slot > 0 {
                self.ind_get(cx, blk, slot - 1)?
            } else {
                0
            };
            pref = self.blkpref(sum, ino, ip, lbn, ix64(slot), prev);
        }
        let new = self.alloc(cx, sum, ino, int64(lbn), pref, bsize, reserve)?;
        ip.blocks += bsize / DEV_BSIZE;
        if clear && !metadata {
            self.zero_data(cx, new * fsize, bsize)?;
        } else if let Some(v) = new_space {
            v.zeroed.push((lbn * bsize, bsize));
        }
        self.ind_set(cx, blk, slot, new)?;
        if metadata {
            self.soft(cx, |d| d.dir_block(ino, lbn, new, None));
        }
        Ok(new)
    }

    /// Takes back the indirect blocks a failed [`Self::balloc`] made, the
    /// pointers to them first: without soft updates the indirect block
    /// that pointed to one is written at once and the block freed; with
    /// them, the frees wait for those pointers (and the inode) to go out.
    fn unwind_indirects(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        fresh: &[(u64, Pointer)],
    ) {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let fsize = u64::from(sb.fsize);
        let list: Vec<(u64, u64)> = fresh.iter().map(|&(nb, _)| (nb, bsize)).collect();
        let id = self.soft(cx, |d| d.defer(Work::Free(list)));
        for &(nb, from) in fresh.iter().rev() {
            match from {
                Pointer::Root(level) => {
                    ip.ib[level] = 0;
                    let slot = Slot::Inode {
                        ino,
                        index: NDIRECT + level,
                    };
                    self.soft(cx, |d| {
                        d.cancel_slot(slot);
                        if let Some(id) = id {
                            d.wait_copy(id, ino);
                        }
                    });
                }
                Pointer::Entry(parent, index) => {
                    let at = parent * fsize;
                    let _ = self.io.modify(
                        cx,
                        at,
                        idx(sb.bsize),
                        Fill::Read,
                        self.ordered(),
                        &mut |b| {
                            b[index * 8..index * 8 + 8].fill(0);
                            self.soft(cx, |d| {
                                d.cancel_slot(Slot::Indirect { at, index });
                                if let Some(id) = id {
                                    d.wait_buffer(id, at);
                                }
                            });
                        },
                    );
                }
            }
            ip.blocks = ip.blocks.saturating_sub(bsize / DEV_BSIZE);
            self.soft(cx, |d| d.forget_buffer(nb * fsize, ino));
            if id.is_none() {
                let _ = self.blkfree(cx, sum, nb, bsize);
            } else {
                self.io.forget(cx, nb * fsize, idx(sb.bsize));
            }
        }
        if let Some(id) = id {
            self.soft(cx, |d| d.arm(id));
        }
    }

    /// Sets file `ino`'s size to `length` (FreeBSD's `ffs_truncate`,
    /// without soft updates). Growing gives the last byte's block space,
    /// zeroed. Shrinking zeroes the rest of a partial last block on the
    /// disk, writes the inode (now) with the pointers past the end gone,
    /// and then frees those blocks, a kept indirect block rewritten before
    /// its children go. The caller writes the inode afterwards.
    #[allow(clippy::too_many_arguments)]
    pub fn truncate(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        length: u64,
        reserve: Reserve,
        metadata: bool,
    ) -> Result<(), Error> {
        self.truncate_in(cx, sum, ino, ip, length, reserve, metadata, None)
    }

    /// As [`Self::truncate`] for a regular file whose caller keeps the
    /// file's data in a page cache (as FreeBSD's `ffs_truncate` works in
    /// the buffer cache, writing later): nothing is zeroed on the disk.
    /// New blocks, fragments grown or moved, and the ranges that must read
    /// as zeros go into `new` for the caller to put in its pages, with the
    /// inode and the summary still held (see [`Self::balloc_new`]).
    #[allow(clippy::too_many_arguments)]
    pub fn truncate_new(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        length: u64,
        reserve: Reserve,
        new: &mut NewSpace,
    ) -> Result<(), Error> {
        self.truncate_in(cx, sum, ino, ip, length, reserve, false, Some(new))
    }

    #[allow(clippy::too_many_arguments)]
    fn truncate_in(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        length: u64,
        reserve: Reserve,
        metadata: bool,
        mut new: Option<&mut NewSpace>,
    ) -> Result<(), Error> {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let fsize = u64::from(sb.fsize);
        if length > sb.maxfilesize {
            return Err(Error::TooBig);
        }
        let _op = self.op(cx);
        if length == ip.size {
            return Ok(());
        }
        if length > ip.size {
            let last = length - 1;
            let lbn = last / bsize;
            let old = ip.size;
            let before = self.bmap(cx, ip, lbn)?;
            let addr = match new.as_deref_mut() {
                Some(n) => {
                    self.balloc_in(cx, sum, ino, ip, last, 1, reserve, false, false, Some(n))?
                }
                None => self.balloc(cx, sum, ino, ip, last, 1, reserve, before == 0, metadata)?,
            };
            // An existing block that now holds more of the file: what lay
            // past the old end reads as zeros.
            if before != 0 && !metadata && old / bsize == lbn {
                let space = u64::from(sb.block_size(length, lbn));
                let from = old % bsize;
                match new.as_deref_mut() {
                    Some(n) => n.cleared.push((lbn * bsize + from, space - from)),
                    None => self.zero_data(cx, addr * fsize + from, space - from)?,
                }
            }
            ip.size = length;
            return Ok(());
        }
        // Shrinking. UFS files never end in a hole: the block that ends up
        // last is allocated if it is not (and zeroed); if partial, the rest
        // of it past the new end is zeroed on the disk, and in the direct
        // blocks its fragments past the end go (FreeBSD's `ffs_truncate`).
        let offset = length % bsize;
        let mut tail_free = None;
        if length > 0 {
            let lbn = (length - 1) / bsize;
            let blkno = self.bmap(cx, ip, lbn)?;
            if blkno == 0 || offset != 0 {
                let addr = match new.as_deref_mut() {
                    Some(n) => self.balloc_in(
                        cx,
                        sum,
                        ino,
                        ip,
                        length - 1,
                        1,
                        reserve,
                        false,
                        false,
                        Some(n),
                    )?,
                    None => {
                        self.balloc(cx, sum, ino, ip, length - 1, 1, reserve, true, metadata)?
                    }
                };
                let oldspace = u64::from(sb.block_size(ip.size, lbn));
                if offset != 0 && !metadata {
                    match new {
                        // What stays of the block, past the new end: the
                        // fragments past that go (below).
                        Some(n) => {
                            let kept = u64::from(sb.block_size(length, lbn));
                            n.cleared.push((lbn * bsize + offset, kept - offset));
                        }
                        None => self.zero_data(cx, addr * fsize + offset, oldspace - offset)?,
                    }
                }
                if lbn < NDADDR {
                    let newspace = u64::from(sb.block_size(length, lbn));
                    if newspace < oldspace {
                        // A pointer waiting for the block's data waits for
                        // what stays of it.
                        self.soft(cx, |d| d.shrink_block(addr, newspace));
                        tail_free =
                            Some((addr + u64::from(sb.numfrags(newspace)), oldspace - newspace));
                    }
                }
            }
        }
        let old_size = ip.size;
        let olddb = ip.db;
        let oldib = ip.ib;
        // The last block kept, and at each level the last kept index.
        let lastblock = int64(length.div_ceil(bsize)) - 1;
        let nindir = i64::from(sb.nindir);
        let mut lastiblock = [0i64; NIADDR];
        lastiblock[0] = lastblock - ix64(NDIRECT);
        lastiblock[1] = lastiblock[0] - nindir;
        lastiblock[2] = lastiblock[1] - nindir * nindir;
        if self.soft {
            return self.truncate_soft(
                cx,
                sum,
                ino,
                ip,
                length,
                (lastblock, lastiblock),
                tail_free,
                metadata,
            );
        }
        for i in 0..NDIRECT {
            if ix64(i) > lastblock {
                ip.db[i] = 0;
            }
        }
        for (ib, last) in ip.ib.iter_mut().zip(lastiblock) {
            if last < 0 {
                *ib = 0;
            }
        }
        ip.size = length;
        self.write_inode(cx, ino, ip, Mode::Sync)?;
        let mut released = 0u64;
        for level in (0..NIADDR).rev() {
            let bn = oldib[level];
            if bn != 0 {
                released += self.indirtrunc(cx, sum, bn, level, lastiblock[level])?;
                if lastiblock[level] < 0 {
                    self.blkfree(cx, sum, bn, bsize)?;
                    released += bsize / DEV_BSIZE;
                }
            }
            // The end lies under this level: those below are kept whole
            // (FreeBSD's `goto done`).
            if lastiblock[level] >= 0 {
                break;
            }
        }
        for i in (0..NDIRECT).rev() {
            if ix64(i) <= lastblock {
                break;
            }
            let bn = olddb[i];
            if bn == 0 {
                continue;
            }
            let space = u64::from(sb.block_size(old_size, len64(i)));
            self.blkfree(cx, sum, bn, space)?;
            released += space / DEV_BSIZE;
        }
        if let Some((at, len)) = tail_free {
            self.blkfree(cx, sum, at, len)?;
            released += len / DEV_BSIZE;
        }
        ip.blocks = ip.blocks.saturating_sub(released);
        Ok(())
    }

    /// The shrinking part of [`Self::truncate`] with soft updates: the
    /// pointers past the end go now, and everything they reached is freed
    /// once the inode, and each indirect block kept, is on the disk without
    /// them (FreeBSD's `softdep_setup_freeblocks`). A file (not a
    /// directory) emptied whose inode never reached the disk has them
    /// freed now ([`Self::drop_pointers`]).
    #[allow(clippy::too_many_arguments)]
    fn truncate_soft(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &mut Inode,
        length: u64,
        (lastblock, lastiblock): (i64, [i64; NIADDR]),
        tail_free: Option<(u64, u64)>,
        metadata: bool,
    ) -> Result<(), Error> {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let fsize = u64::from(sb.fsize);
        // What the file held, and fragments moved away from that the disk
        // may still show (not in its block count).
        let mut frees = Vec::new();
        // The indirect blocks among it, by level.
        let mut above: [Vec<(u64, u64)>; NIADDR] = Default::default();
        let mut moved = Vec::new();
        let mut kept = Vec::new();
        // For the journal: each block that goes, as which block of the
        // file (fragment, count of fragments).
        let mut gone: Vec<(i64, u64, u64)> = Vec::new();
        // The level the end lies under (if an indirect one): those below
        // it are kept whole (FreeBSD's `goto done`).
        let cut_level = (0..NIADDR).rev().find(|&l| lastiblock[l] >= 0);
        for level in (0..NIADDR).rev() {
            if cut_level.is_some_and(|c| level < c) {
                break;
            }
            let bn = ip.ib[level];
            if bn == 0 {
                continue;
            }
            let last = lastiblock[level];
            let first = self.indir_first(level);
            self.collect_indir(
                cx,
                ino,
                (bn, first),
                level,
                last,
                metadata,
                &mut frees,
                &mut above,
                &mut moved,
                &mut kept,
                &mut gone,
            )?;
            // A root kept is recorded as well: until its indirect block
            // is on the disk without its tail, the inode goes out without
            // the root (below), and all under it is then nobody's.
            gone.push((-int64(first) - ix64(level), bn, u64::from(sb.frag)));
            if lastiblock[level] < 0 {
                above[level].push((bn, bsize));
                let slot = Slot::Inode {
                    ino,
                    index: NDIRECT + level,
                };
                self.soft(cx, |d| {
                    moved.extend(d.cancel_slot(slot));
                    moved.extend(d.forget_buffer(bn * fsize, ino));
                });
                self.io.forget(cx, bn * fsize, idx(sb.bsize));
                ip.ib[level] = 0;
            }
        }
        for i in (0..NDIRECT).rev() {
            if ix64(i) <= lastblock {
                break;
            }
            let bn = ip.db[i];
            if bn == 0 {
                continue;
            }
            let space = u64::from(sb.block_size(ip.size, len64(i)));
            frees.push((bn, space));
            gone.push((ix64(i), bn, u64::from(sb.numfrags(space))));
            self.soft(cx, |d| {
                moved.extend(d.cancel_slot(Slot::Inode { ino, index: i }));
                if metadata {
                    moved.extend(d.forget_buffer(bn * fsize, ino));
                }
            });
            if metadata {
                self.io.forget(cx, bn * fsize, idx64(space));
            }
            ip.db[i] = 0;
        }
        if let Some(tail) = tail_free {
            frees.push(tail);
            // The whole of the block it was the end of, as it was: the
            // reader frees what the inode's size on the disk leaves out.
            let lbn = idx64((length - 1) / bsize);
            let start = ip.db[lbn];
            let frags = tail.0.saturating_sub(start) + tail.1 / fsize;
            gone.push((ix64(lbn), start, frags));
        }
        let released: u64 = frees
            .iter()
            .chain(above.iter().flatten())
            .map(|(_, n)| n / DEV_BSIZE)
            .sum();
        frees.extend(moved);
        // In the journal before the inode, or any indirect block, can go
        // out without them (FreeBSD's `softdep_journal_freeblocks`).
        self.journal(cx, |j| {
            for &(lbn, blkno, frags) in &gone {
                j.block(crate::journal::BlkRec {
                    op: crate::journal::JOP_FREEBLK,
                    ino,
                    blkno,
                    lbn,
                    frags: u16::try_from(frags).unwrap_or(0),
                    oldfrags: 0,
                });
            }
        });
        // With a journal the indirect blocks wait for what is under them
        // ([`Work::FreeUp`]).
        let frees = if self.journaled() && above.iter().any(|a| !a.is_empty()) {
            let mut stages = alloc::vec![frees];
            stages.extend(above);
            Work::FreeUp(stages)
        } else {
            frees.extend(above.into_iter().flatten());
            Work::Free(frees)
        };
        if length == 0 && !metadata {
            // Nothing is kept: the inode goes into its block without the
            // pointers, which settles when what they reached goes.
            ip.size = 0;
            ip.blocks = ip.blocks.saturating_sub(released);
            return self.drop_pointers(cx, sum, ino, ip, frees, true);
        }
        let Some(id) = self.soft(cx, |d| d.defer(frees)) else {
            return Err(Error::ReadOnly);
        };
        ip.size = length;
        ip.blocks = ip.blocks.saturating_sub(released);
        self.soft(cx, |d| d.wait_copy(id, ino));
        // Indirect blocks kept lose their tails, which fsck must never see
        // under either size: the inode goes out first, now, with the roots
        // over them cleared (on the disk the file then ends in a hole of
        // its indirect blocks, which fsck shortens), then the tails, now.
        // Each root comes back once its indirect block holds a pointer on
        // the disk.
        if !kept.is_empty() {
            let mut cut = ip.clone();
            if let Some(level) = cut_level {
                cut.ib[level] = 0;
            }
            self.write_inode(cx, ino, &cut, Mode::Sync)?;
        }
        // Deepest first: an indirect block left empty on the disk is known
        // as such before the one above it goes out.
        for (bn, keep) in kept.into_iter().rev() {
            let at = bn * fsize;
            self.io
                .modify(cx, at, idx(sb.bsize), Fill::Read, Mode::Sync, &mut |b| {
                    b[keep * 8..].fill(0);
                    self.soft(cx, |d| {
                        d.indirect(at);
                        d.wait_buffer(id, at);
                    });
                })?;
        }
        let r = self.write_inode(cx, ino, ip, Mode::Delayed);
        self.soft(cx, |d| d.arm(id));
        r
    }

    /// With soft updates: copies inode `ino`, which has just lost its
    /// pointers to the fragments `frees`, into its block (a delayed write),
    /// and with that buffer held settles when they are freed. If `now`
    /// allows and the inode has never reached the disk
    /// ([`crate::softdep::Deps::unwritten`]), they are freed here: no
    /// pointer to them is on the disk, a write of the inode's block under
    /// way carries the inode zeroed, and any later one finds the pointers
    /// gone (FreeBSD's `softdep_setup_freeblocks`: with the bitmap
    /// dependency still there the `freeblks` is `COMPLETE` at once, and
    /// `handle_workitem_freeblocks` runs before it returns). Otherwise
    /// they wait, as deferred work, for this copy to be on the disk.
    pub(crate) fn drop_pointers(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        ino: u32,
        ip: &Inode,
        frees: Work,
        now: bool,
    ) -> Result<(), Error> {
        let sb = &self.sb;
        let (block, within) = sb.inode_location(ino);
        let bytes = ip.encode(sb);
        let mut frees = Some(frees);
        let mut free_now = None;
        let later = |d: &mut crate::softdep::Deps, work: Work| {
            let id = d.defer(work);
            d.wait_copy(id, ino);
            id
        };
        let r = self.io.modify(
            cx,
            block,
            idx(sb.bsize),
            Fill::Read,
            Mode::Delayed,
            &mut |b| {
                b[within..within + crate::inode::SIZE].copy_from_slice(&bytes);
                self.soft(cx, |d| {
                    let Some(list) = frees.take() else {
                        return;
                    };
                    if now && d.unwritten(ino) {
                        free_now = Some(list);
                        d.inode_copied(ino);
                    } else {
                        let id = later(d, list);
                        d.inode_copied(ino);
                        d.arm(id);
                    }
                });
            },
        );
        // The block could not be had: they wait for the inode's next copy.
        if let Some(list) = frees.take() {
            self.soft(cx, |d| {
                let id = later(d, list);
                d.arm(id);
            });
        }
        r?;
        match free_now {
            Some(Work::Free(list)) => self.apply_free(cx, sum, &list),
            Some(Work::FreeUp(stages)) => self.apply_free_up(cx, sum, stages),
            Some(Work::FreeFile { .. } | Work::Unlink { .. }) | None => Ok(()),
        }
    }

    /// With soft updates: collects into `frees` what the indirect block at
    /// `bn` (of `level`) maps past file block `lastbn` of its range (-1:
    /// all of it), forgetting the pointers and the freed indirect blocks
    /// (fragments moved away from by those pointers go into `moved`), and
    /// into `kept` the indirect blocks that keep some (with the first
    /// entry they lose). `first` is the first file block it maps; `gone`
    /// gets what the journal names of the blocks freed.
    #[allow(clippy::too_many_arguments)]
    fn collect_indir(
        &self,
        cx: &B::Cx,
        ino: u32,
        (bn, first): (u64, u64),
        level: usize,
        lastbn: i64,
        metadata: bool,
        frees: &mut Vec<(u64, u64)>,
        above: &mut [Vec<(u64, u64)>; NIADDR],
        moved: &mut Vec<(u64, u64)>,
        kept: &mut Vec<(u64, usize)>,
        gone: &mut Vec<(i64, u64, u64)>,
    ) -> Result<(), Error> {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let fsize = u64::from(sb.fsize);
        let nindir = idx(sb.nindir);
        let factor = i64::from(sb.nindir).pow(count32(level));
        let last = if lastbn < 0 { -1 } else { lastbn / factor };
        let mut entries = alloc::vec![0u64; nindir];
        self.io.read(cx, bn * fsize, idx(sb.bsize), &mut |b| {
            for (e, c) in entries.iter_mut().zip(b.as_chunks::<8>().0) {
                *e = u64::from_le_bytes(*c);
            }
        })?;
        // The journal names what goes from a block that stays, entry by
        // entry; a block that goes whole is named by whoever pointed at
        // it, and `fsck_ffs` follows it (`blk_free_lbn`), so a file's
        // records stay few however large it is (FreeBSD's
        // `softdep_journal_freeblocks` and `setup_trunc_indir`). What the
        // block on the disk does not show yet has records of its own,
        // from when it was allocated: a checkpoint retires those only
        // with every block written.
        let record = lastbn >= 0;
        // `last` is -1 or more.
        let first_free = usize::try_from(last + 1).unwrap_or(0);
        if last >= 0 {
            kept.push((bn, first_free));
        }
        for (i, &nb) in entries.iter().enumerate().skip(first_free) {
            if nb == 0 {
                continue;
            }
            if nb >= sb.size {
                return Err(Error::Corrupt("block address"));
            }
            // `factor` is positive.
            let under = first + len64(i) * factor.cast_unsigned();
            if level > 0 {
                self.collect_indir(
                    cx,
                    ino,
                    (nb, under),
                    level - 1,
                    -1,
                    metadata,
                    frees,
                    above,
                    moved,
                    kept,
                    gone,
                )?;
                if record {
                    gone.push((-int64(under) - ix64(level - 1), nb, u64::from(sb.frag)));
                }
            } else if record {
                gone.push((int64(under), nb, u64::from(sb.frag)));
            }
            if level > 0 {
                above[level - 1].push((nb, bsize));
            } else {
                frees.push((nb, bsize));
            }
            let at = bn * fsize;
            self.soft(cx, |d| {
                moved.extend(d.cancel_slot(Slot::Indirect { at, index: i }));
                if level > 0 || metadata {
                    moved.extend(d.forget_buffer(nb * fsize, ino));
                }
            });
            if level > 0 || metadata {
                self.io.forget(cx, nb * fsize, idx(sb.bsize));
            }
        }
        if level > 0 && last >= 0 {
            let nb = entries[usize::try_from(last).unwrap_or(0)];
            if nb != 0 {
                let under = first + last.cast_unsigned() * factor.cast_unsigned();
                let last = lastbn % factor;
                self.collect_indir(
                    cx,
                    ino,
                    (nb, under),
                    level - 1,
                    last,
                    metadata,
                    frees,
                    above,
                    moved,
                    kept,
                    gone,
                )?;
            }
        }
        Ok(())
    }

    /// Frees what the indirect block at `bn` (of `level`: 0 points at data
    /// blocks) maps past file block `lastbn` of its range (-1: all of it),
    /// rewriting the block first if it keeps some (FreeBSD's
    /// `ffs_indirtrunc`). Returns the 512-byte units released (not the
    /// block itself).
    fn indirtrunc(
        &self,
        cx: &B::Cx,
        sum: &mut Summary,
        bn: u64,
        level: usize,
        lastbn: i64,
    ) -> Result<u64, Error> {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let nindir = idx(sb.nindir);
        let factor = i64::from(sb.nindir).pow(count32(level));
        let last = if lastbn < 0 { -1 } else { lastbn / factor };
        let mut entries = alloc::vec![0u64; nindir];
        self.io
            .read(cx, bn * u64::from(sb.fsize), idx(sb.bsize), &mut |b| {
                for (e, c) in entries.iter_mut().zip(b.as_chunks::<8>().0) {
                    *e = u64::from_le_bytes(*c);
                }
            })?;
        if last >= 0 {
            // `last` is not negative here.
            let keep = usize::try_from(last + 1).unwrap_or(0);
            self.io.modify(
                cx,
                bn * u64::from(sb.fsize),
                idx(sb.bsize),
                Fill::Read,
                Mode::Sync,
                &mut |b| {
                    b[keep * 8..].fill(0);
                },
            )?;
        }
        let mut released = 0;
        // `last` is -1 or more.
        let first_free = usize::try_from(last + 1).unwrap_or(0);
        for i in (first_free..nindir).rev() {
            let nb = entries[i];
            if nb == 0 {
                continue;
            }
            if nb >= sb.size {
                return Err(Error::Corrupt("block address"));
            }
            if level > 0 {
                released += self.indirtrunc(cx, sum, nb, level - 1, -1)?;
            }
            self.blkfree(cx, sum, nb, bsize)?;
            released += bsize / DEV_BSIZE;
        }
        if level > 0 && last >= 0 {
            let nb = entries[usize::try_from(last).unwrap_or(0)];
            if nb != 0 {
                released += self.indirtrunc(cx, sum, nb, level - 1, lastbn % factor)?;
            }
        }
        Ok(released)
    }
}

/// Where a new indirect block is pointed to from.
#[derive(Clone, Copy, Debug)]
enum Pointer {
    /// The inode's root of that level.
    Root(usize),
    /// An entry of the indirect block at that fragment.
    Entry(u64, usize),
}

/// The direct pointer before `lbn` (for `blkpref`), 0 for the first.
fn prev_db(ip: &Inode, lbn: u64) -> u64 {
    if lbn == 0 { 0 } else { ip.db[idx64(lbn) - 1] }
}
