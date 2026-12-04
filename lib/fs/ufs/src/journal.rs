// SPDX-License-Identifier: BSD-2-Clause
//! The soft updates journal (SU+J, docs/VFS.md §10.3 stage 4): the records
//! FreeBSD's `fsck_ffs` reads after a crash to repair, in seconds, what
//! soft updates alone leaves for a full check (blocks and inodes allocated
//! that nothing points at, link counts too high).
//!
//! The journal is the file `.sujournal` in the root directory, made by
//! `tunefs -j enable` or `newfs -j`. It is written as a ring of segments.
//! A segment is one to a file-system block's worth of device sectors;
//! every sector starts with a segment header ([`JREC_SIZE`] bytes: the
//! segment's sequence number, the oldest sequence number still needed,
//! how many records the segment holds, how many sectors, and the time of
//! the mount that wrote it) followed by records of the same size.
//!
//! A record names an inode or a block whose state on the disk may not be
//! what the file system means until writes still to come are done:
//! - a reference added to or removed from a directory (the inode's link
//!   count before the change, the directory, and the entry's offset);
//! - fragments allocated to, or freed from, a block of a file.
//!
//! `fsck_ffs` does not redo or undo operations. For each inode with
//! reference records it counts the entries really there and sets the link
//! count (freeing the inode if none is left); for each block record it
//! frees the fragments the inode does not really hold. So the rules are:
//! - **Write ahead:** a record is on the disk before any metadata its
//!   operation changed, and before file data lands in a block it
//!   allocates ([`Journal::take`] gives the segments to write; the caller
//!   writes them, waits, and only then writes the buffer).
//! - **In order:** segments are given up oldest first, and only when
//!   everything their operations changed is on the disk
//!   ([`Journal::retire`]).
//!
//! Records are given up at checkpoints: when no operation is under way,
//! the soft updates tracker waits for nothing, and no metadata is dirty,
//! every record made before that moment is done. FreeBSD's kernel gives
//! each segment up as its own records complete; a checkpoint gives up no
//! less than that would at the same moment, and needs no dependency on
//! each record. The journal half full asks for a checkpoint before any
//! new operation starts ([`Journal::wants_checkpoint`]; FreeBSD's kernel
//! makes operations wait too, `softdep_prealloc` and `journal_suspend`);
//! the other half is for the operations under way and the work already
//! owed, whose records are few (a truncation names a block that goes
//! whole once, however much hangs under it).
//!
//! Should it fill all the same, nothing still needed is written over
//! (`fsck_ffs -p` stops at a broken sequence and asks for a manual
//! check): the journal is set aside instead ([`Journal::doomed`]). The
//! caller writes the superblock without `FS_SUJ`, and only then lets
//! other metadata out; from there to the next mount the file system has
//! soft updates alone, and after a crash `fsck_ffs -p` does its full
//! check. The file keeps the flags `tunefs -j disable` would clear, which
//! is how the next mount knows to take the journal up again.
//!
//! Two records here have no counterpart in FreeBSD's kernel, though the
//! reader takes them as any other. Both are references added at
//! [`NO_OFFSET`] or past it ([`Journal::look_at`]), where no entry can
//! be, so they count for nothing and only make `fsck_ffs` look at the
//! inode:
//! - A new inode gets one when it is allocated, since its entry's offset
//!   is not known yet (FreeBSD's kernel holds the record back, and rolls
//!   the allocation back in the bitmap it writes meanwhile); the record
//!   of the entry follows.
//! - An inode with no name left that is still open gets one whenever a
//!   checkpoint gives up the record of its last removal (FreeBSD's kernel
//!   chains such inodes on the disk from `fs_sujfree`).
//!
//! The tracker is plain data and does no I/O, as [`crate::softdep::Deps`]
//! which holds it.
//!
//! Behavior reference: sys/ufs/ffs/fs.h (the record formats),
//! sys/ufs/ffs/ffs_softdep.c (`softdep_process_journal`, `jseg_write`,
//! `journal_mount`), sbin/fsck_ffs/suj.c (what a reader requires).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// The size of a record and of a segment header (`JREC_SIZE`).
pub const JREC_SIZE: usize = 32;
/// The smallest journal FreeBSD accepts (`SUJ_MIN`).
pub const SUJ_MIN: u64 = 4 * 1024 * 1024;
/// The journal's name in the root directory (`SUJ_FILE`).
pub const SUJ_FILE: &[u8] = b".sujournal";
/// The offset of a directory's `.` entry (`DOT_OFFSET`).
pub const DOT_OFFSET: u64 = 0;
/// The offset of a directory's `..` entry (`DOTDOT_OFFSET`).
pub const DOTDOT_OFFSET: u64 = 12;
/// An offset no directory entry has (a directory is smaller than 2 GiB).
pub const NO_OFFSET: u64 = 1 << 40;

/// `JOP_ADDREF`: a reference to an inode added.
pub const JOP_ADDREF: u32 = 1;
/// `JOP_REMREF`: a reference to an inode removed.
pub const JOP_REMREF: u32 = 2;
/// `JOP_NEWBLK`: fragments allocated.
pub const JOP_NEWBLK: u32 = 3;
/// `JOP_FREEBLK`: fragments, or a tree of blocks, freed.
pub const JOP_FREEBLK: u32 = 4;

/// A reference record (`struct jrefrec`): the entry at `diroff` of
/// directory `parent` names `ino`, or no longer does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefRec {
    /// [`JOP_ADDREF`] or [`JOP_REMREF`].
    pub op: u32,
    pub ino: u32,
    pub parent: u32,
    /// The inode's link count before this change.
    pub nlink: u16,
    /// The inode's mode (its type is what counts).
    pub mode: u16,
    pub diroff: u64,
}

impl RefRec {
    /// As on the disk.
    #[must_use]
    pub fn encode(&self) -> [u8; JREC_SIZE] {
        let mut b = [0u8; JREC_SIZE];
        b[0..4].copy_from_slice(&self.op.to_le_bytes());
        b[4..8].copy_from_slice(&self.ino.to_le_bytes());
        b[8..12].copy_from_slice(&self.parent.to_le_bytes());
        b[12..14].copy_from_slice(&self.nlink.to_le_bytes());
        b[14..16].copy_from_slice(&self.mode.to_le_bytes());
        b[16..24].copy_from_slice(&self.diroff.to_le_bytes());
        b
    }
}

/// A block record (`struct jblkrec`): `frags` fragments from fragment
/// `blkno` on are, or are no longer, block `lbn` of inode `ino`. `lbn` is
/// negative for an indirect block (minus the first block it maps, minus
/// its height above the data) and for extended attribute blocks (-1 and
/// -2), as FreeBSD numbers them (`ufs_getlbns`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlkRec {
    /// [`JOP_NEWBLK`] or [`JOP_FREEBLK`].
    pub op: u32,
    pub ino: u32,
    pub blkno: u64,
    pub lbn: i64,
    pub frags: u16,
    /// For an allocation that grew fragments in place, how many there
    /// were (readers recompute it; FreeBSD's kernel fills it in).
    pub oldfrags: u16,
}

impl BlkRec {
    /// As on the disk.
    #[must_use]
    pub fn encode(&self) -> [u8; JREC_SIZE] {
        let mut b = [0u8; JREC_SIZE];
        b[0..4].copy_from_slice(&self.op.to_le_bytes());
        b[4..8].copy_from_slice(&self.ino.to_le_bytes());
        b[8..16].copy_from_slice(&self.blkno.to_le_bytes());
        b[16..24].copy_from_slice(&self.lbn.to_le_bytes());
        b[24..26].copy_from_slice(&self.frags.to_le_bytes());
        b[26..28].copy_from_slice(&self.oldfrags.to_le_bytes());
        b
    }
}

/// A segment on the disk still needed.
#[derive(Clone, Copy, Debug)]
struct Seg {
    seq: u64,
    sectors: usize,
    /// One past the last record it holds, counted from the mount.
    end: u64,
}

/// A point in the sequence of records ([`Journal::mark`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mark(u64);

/// A journal being written.
#[derive(Debug)]
pub struct Journal {
    /// The byte address of each whole file-system block of the file.
    blocks: Vec<u64>,
    /// Device sectors in a file-system block, and a sector's bytes.
    per_block: usize,
    sector: usize,
    /// The mount's time (`fs_mtime`), which every segment carries.
    mtime: i64,
    /// The next sector to write, counted through the file.
    head: usize,
    /// The segments still needed, oldest first, and their sectors.
    live: VecDeque<Seg>,
    used: usize,
    next_seq: u64,
    /// Records not yet in a segment.
    pending: Vec<[u8; JREC_SIZE]>,
    /// Records ever made, and operations under way.
    made: u64,
    open: usize,
    /// Nearly out of room, or out of it: to be set aside.
    doomed: bool,
}

impl Journal {
    /// A journal over the file's `blocks` (byte addresses of its whole
    /// file-system blocks of `bsize` bytes, in file order) on a device of
    /// `sector`-byte sectors, for the mount made at `mtime`.
    #[must_use]
    pub fn new(blocks: Vec<u64>, bsize: u32, sector: u32, mtime: i64) -> Self {
        let sector = sector.max(512) as usize;
        Self {
            blocks,
            per_block: (bsize as usize / sector).max(1),
            sector,
            mtime,
            head: 0,
            live: VecDeque::new(),
            used: 0,
            next_seq: 1,
            pending: Vec::new(),
            made: 0,
            open: 0,
            doomed: false,
        }
    }

    /// Uses only the first `blocks` blocks of the file from now on (for
    /// tests: a small journal goes round soon).
    #[cfg(test)]
    pub(crate) fn limit(&mut self, blocks: usize) {
        self.blocks.truncate(blocks);
    }

    /// Sectors in the file.
    fn total(&self) -> usize {
        self.blocks.len() * self.per_block
    }

    /// Records a sector holds after its header.
    fn per_sector(&self) -> usize {
        self.sector / JREC_SIZE - 1
    }

    fn push(&mut self, rec: [u8; JREC_SIZE]) {
        self.made += 1;
        self.pending.push(rec);
        // The last eighth is not to be counted on: a segment may have to
        // stop short at the end of a block.
        let pending = self.pending.len().div_ceil(self.per_sector());
        if (self.used + pending) * 8 > self.total() * 7 {
            self.doomed = true;
        }
    }

    /// Records a reference added or removed.
    pub fn reference(&mut self, rec: RefRec) {
        self.push(rec.encode());
    }

    /// Records fragments allocated or freed.
    pub fn block(&mut self, rec: BlkRec) {
        self.push(rec.encode());
    }

    /// Records that inode `ino` (of `mode`) is to be looked at: a
    /// reference at [`NO_OFFSET`] or past it of `parent`, which counts
    /// for nothing. Each takes an offset of its own: `fsck_ffs` puts a
    /// record that names an offset already seen in the earlier one's
    /// place (`ino_add_ref`) or drops it, and frees an inode as the kind
    /// the last record says. One at its own offset is last when made, so
    /// an inode number used again is freed as what it is now, and the
    /// group's count of directories stays right.
    pub fn look_at(&mut self, ino: u32, parent: u32, mode: u16) {
        self.reference(RefRec {
            op: JOP_ADDREF,
            ino,
            parent,
            nlink: 0,
            mode,
            diroff: NO_OFFSET + (self.made & (NO_OFFSET - 1)),
        });
    }

    /// An operation that makes records begins: until it ends
    /// ([`Self::op_end`]) no checkpoint is taken.
    pub fn op_begin(&mut self) {
        self.open += 1;
    }

    /// An operation ends: all it changed is in buffers, in-core inodes,
    /// or the tracker.
    pub fn op_end(&mut self) {
        self.open = self.open.saturating_sub(1);
    }

    /// Whether records wait to be written.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The pending records as segments to write, in order: each the byte
    /// address on the device and the bytes. The caller writes them all,
    /// and waits, before anything else of the file system goes out. With
    /// no room left the rest stay pending ([`Self::has_pending`]) and the
    /// journal is [`Self::doomed`]: nothing they cover may go out until
    /// the journal is set aside.
    pub fn take(&mut self) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        let per_sector = self.per_sector();
        let total = self.total();
        let mut from = 0;
        while from < self.pending.len() {
            let left = self.pending.len() - from;
            // Never across a file-system block: the file's blocks need
            // not lie in a row on the device.
            let within = self.head % self.per_block;
            let sectors = left
                .div_ceil(per_sector)
                .min(self.per_block - within)
                .min(total - self.used.min(total));
            if sectors == 0 {
                self.doomed = true;
                self.pending.drain(..from);
                return out;
            }
            let count = left.min(sectors * per_sector);
            let seq = self.next_seq;
            self.next_seq += 1;
            let oldest = self.live.front().map_or(seq, |s| s.seq);
            let mut bytes = alloc::vec![0u8; sectors * self.sector];
            let mut records = self.pending[from..from + count].iter();
            for chunk in bytes.chunks_exact_mut(self.sector) {
                chunk[0..8].copy_from_slice(&seq.to_le_bytes());
                chunk[8..16].copy_from_slice(&oldest.to_le_bytes());
                chunk[16..18].copy_from_slice(&u16::try_from(count).unwrap_or(0).to_le_bytes());
                chunk[18..20].copy_from_slice(&u16::try_from(sectors).unwrap_or(0).to_le_bytes());
                // `jsr_crc` is 0, as FreeBSD writes it.
                chunk[24..32].copy_from_slice(&self.mtime.to_le_bytes());
                for slot in chunk[JREC_SIZE..].as_chunks_mut::<JREC_SIZE>().0 {
                    match records.next() {
                        Some(r) => slot.copy_from_slice(r),
                        None => break,
                    }
                }
            }
            let at = self.blocks[self.head / self.per_block] + (within * self.sector) as u64;
            out.push((at, bytes));
            from += count;
            self.head = (self.head + sectors) % total;
            self.used += sectors;
            let end = self.made - (self.pending.len() - from) as u64;
            self.live.push_back(Seg { seq, sectors, end });
        }
        self.pending.clear();
        out
    }

    /// Now, if this is a moment a checkpoint may be taken at: no operation
    /// is under way. The caller has found the tracker idle with the same
    /// lock held, and next finds no in-core inode and no buffer dirty;
    /// then every record made before the mark is done.
    #[must_use]
    pub fn mark(&self) -> Option<Mark> {
        (self.open == 0).then_some(Mark(self.made))
    }

    /// Gives up the segments whose records were all made before `mark`.
    pub fn retire(&mut self, mark: Mark) {
        while let Some(s) = self.live.front() {
            if s.end > mark.0 {
                break;
            }
            self.used -= s.sectors;
            self.live.pop_front();
        }
    }

    /// Whether [`Self::retire`] at `mark` would give anything up.
    #[must_use]
    pub fn retires(&self, mark: Mark) -> bool {
        self.live.front().is_some_and(|s| s.end <= mark.0)
    }

    /// Whether any segment is still needed: a checkpoint has something to
    /// give up.
    #[must_use]
    pub fn in_use(&self) -> bool {
        !self.live.is_empty()
    }

    /// Whether the journal is half full, counting `owed` records still
    /// to be made by work already taken on: the caller makes a checkpoint
    /// happen before starting any new operation.
    #[must_use]
    pub fn wants_checkpoint(&self, owed: usize) -> bool {
        let pending = (self.pending.len() + owed).div_ceil(self.per_sector());
        (self.used + pending) * 2 > self.total()
    }

    /// Whether the journal ran out of room, or all but: the caller sets
    /// it aside (the superblock goes out without `FS_SUJ`, then the
    /// journal is dropped) before any other metadata goes out.
    #[must_use]
    pub fn doomed(&self) -> bool {
        self.doomed
    }

    /// The mount time the segments carry.
    #[must_use]
    pub fn mtime(&self) -> i64 {
        self.mtime
    }
}

/// Where an inode's `di_modrev` lies in its bytes on the disk.
pub(crate) const MODREV: core::ops::Range<usize> = 232..240;
/// `SF_IMMUTABLE | SF_NOUNLINK`, the flags of a journal's file.
const JOURNAL_FLAGS: u32 = 0x0002_0000 | 0x0010_0000;

impl<B: crate::BlockIo> crate::Ufs<B> {
    /// Starts journaling, on a file system with `FS_SUJ` about to go
    /// read-write with the mount time `mtime` (FreeBSD's `journal_mount`):
    /// finds the journal's file, and gives the tracker a journal over its
    /// blocks. `good` says the file system is clean, so the journal will
    /// hold all there is to repair: its inode then carries `mtime` (in
    /// `di_modrev`, written now), which is how `fsck_ffs` knows the
    /// journal for good. Otherwise (a forced mount of an unclean file
    /// system) the inode keeps what it had, and `fsck_ffs` does its full
    /// check. The caller writes the superblock, with `mtime`, afterwards.
    pub fn start_journal(&self, cx: &B::Cx, mtime: i64, good: bool) -> Result<(), crate::Error> {
        use crate::Error;
        let sb = &self.sb;
        let root = self.inode(cx, crate::ROOT_INO)?;
        let ino = self.lookup(cx, &root, SUJ_FILE)?.ok_or(Error::NotFound)?;
        let ip = self.inode(cx, ino)?;
        if ip.kind() != crate::inode::Kind::Regular || ip.size < SUJ_MIN {
            return Err(Error::Invalid);
        }
        if ip.nlink != 1 || ip.flags & JOURNAL_FLAGS != JOURNAL_FLAGS {
            return Err(Error::Invalid);
        }
        // Whole blocks only, as FreeBSD's kernel and `fsck_ffs` use it.
        let bsize = u64::from(sb.bsize);
        let fsize = u64::from(sb.fsize);
        let mut blocks = Vec::new();
        for lbn in 0..ip.size / bsize {
            let at = self.bmap(cx, &ip, lbn)?;
            if at == 0 {
                return Err(Error::Invalid);
            }
            blocks.push(at * fsize);
        }
        let stamp = if good { mtime.cast_unsigned() } else { 0 };
        self.journal_ino
            .store(ino, core::sync::atomic::Ordering::Relaxed);
        self.journal_modrev
            .store(stamp, core::sync::atomic::Ordering::Relaxed);
        if good {
            self.write_inode(cx, ino, &ip, crate::Mode::Sync)?;
        }
        let journal = Journal::new(blocks, sb.bsize, self.sector, mtime);
        self.soft(cx, |d| d.set_journal(Some(journal)))
            .ok_or(Error::ReadOnly)?;
        self.journaled
            .store(true, core::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Sets the journal aside, for want of room in it: the superblock
    /// goes out without `FS_SUJ`, now, and then the journal is dropped.
    /// From there to the next mount the file system has soft updates
    /// alone, and `fsck_ffs -p` checks all of it after a crash. Until the
    /// superblock is out, the records that found no room keep the
    /// metadata they cover from going out (the caller's write hook sees
    /// [`Journal::has_pending`] after [`Journal::take`]); the superblock
    /// itself is covered by no record. The summary's copy of the flags
    /// follows at its next write ([`Self::write_summary`]).
    pub fn set_journal_aside(&self, cx: &B::Cx) -> Result<(), crate::Error> {
        if !self.journaled() {
            return Ok(());
        }
        self.io.modify(
            cx,
            crate::sb::SBLOCK,
            crate::sb::SBLOCKSIZE,
            crate::Fill::Read,
            crate::Mode::Sync,
            &mut |b| self.sb.without_flags(b, crate::sb::FS_SUJ),
        )?;
        self.io.flush(cx)?;
        self.stop_journal(cx);
        Ok(())
    }

    /// Whether the journal is half full, counting what the work owed
    /// will add: a checkpoint is due before any new operation starts.
    pub fn journal_wants_checkpoint(&self, cx: &B::Cx) -> bool {
        self.journaled() && self.soft(cx, |d| d.journal_wants_checkpoint()) == Some(true)
    }

    /// Stops journaling (the file system goes read-only, clean).
    pub fn stop_journal(&self, cx: &B::Cx) {
        self.journaled
            .store(false, core::sync::atomic::Ordering::Release);
        self.soft(cx, |d| d.set_journal(None));
    }

    /// The journal's inode number, once known.
    #[must_use]
    pub fn journal_ino(&self) -> Option<u32> {
        match self.journal_ino.load(core::sync::atomic::Ordering::Relaxed) {
            0 => None,
            i => Some(i),
        }
    }

    /// What the journal's inode `ino` carries in `di_modrev` when written,
    /// if `ino` is it and the journal is good.
    pub(crate) fn journal_stamp(&self, ino: u32) -> Option<u64> {
        use core::sync::atomic::Ordering::Relaxed;
        if ino == 0 || self.journal_ino.load(Relaxed) != ino {
            return None;
        }
        match self.journal_modrev.load(Relaxed) {
            0 => None,
            m => Some(m),
        }
    }

    /// The journal's records not yet on the disk, as segments to write
    /// now ([`Journal::take`]): before any buffer of the file system, or
    /// file data, goes out.
    pub fn journal_take(&self, cx: &B::Cx) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        self.journal(cx, |j| out = j.take());
        out
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn blk(n: u64) -> BlkRec {
        BlkRec {
            op: JOP_NEWBLK,
            ino: 7,
            blkno: n * 8,
            lbn: i64::try_from(n).unwrap(),
            frags: 8,
            oldfrags: 0,
        }
    }

    /// The layouts `fsck_ffs` reads (sys/ufs/ffs/fs.h).
    #[test]
    fn records_are_laid_out_as_freebsd_reads_them() {
        let r = RefRec {
            op: JOP_REMREF,
            ino: 0x0102_0304,
            parent: 2,
            nlink: 3,
            mode: 0o100_644,
            diroff: 0x1234,
        }
        .encode();
        assert_eq!(&r[0..4], &2u32.to_le_bytes());
        assert_eq!(&r[4..8], &[4, 3, 2, 1]);
        assert_eq!(&r[8..12], &2u32.to_le_bytes());
        assert_eq!(&r[12..14], &3u16.to_le_bytes());
        assert_eq!(&r[14..16], &0o100_644u16.to_le_bytes());
        assert_eq!(&r[16..24], &0x1234u64.to_le_bytes());
        assert_eq!(&r[24..32], &[0; 8]);
        let b = BlkRec {
            op: JOP_FREEBLK,
            ino: 9,
            blkno: 4096,
            lbn: -12,
            frags: 8,
            oldfrags: 0,
        }
        .encode();
        assert_eq!(&b[0..4], &4u32.to_le_bytes());
        assert_eq!(&b[8..16], &4096u64.to_le_bytes());
        assert_eq!(&b[16..24], &(-12i64).to_le_bytes());
        assert_eq!(&b[24..26], &8u16.to_le_bytes());
    }

    #[test]
    fn a_segment_has_a_header_on_every_sector() {
        // Two blocks of 4096 bytes: 16 sectors of 15 records.
        let mut j = Journal::new(std::vec![1 << 20, 5 << 20], 4096, 512, 77);
        for n in 0..20 {
            j.block(blk(n));
        }
        let segs = j.take();
        assert_eq!(segs.len(), 1);
        let (at, bytes) = &segs[0];
        assert_eq!(*at, 1 << 20);
        assert_eq!(bytes.len(), 1024);
        for sector in bytes.as_chunks::<512>().0 {
            assert_eq!(&sector[0..8], &1u64.to_le_bytes(), "sequence");
            assert_eq!(&sector[8..16], &1u64.to_le_bytes(), "oldest");
            assert_eq!(&sector[16..18], &20u16.to_le_bytes(), "records");
            assert_eq!(&sector[18..20], &2u16.to_le_bytes(), "sectors");
            assert_eq!(&sector[24..32], &77i64.to_le_bytes(), "mount time");
        }
        assert_eq!(&bytes[32..64], &blk(0).encode());
        assert_eq!(&bytes[512 + 32..512 + 64], &blk(15).encode());
        assert!(!j.has_pending());
        // The next one follows it, and names the first as oldest.
        j.block(blk(1));
        let segs = j.take();
        assert_eq!(segs[0].0, (1 << 20) + 1024);
        assert_eq!(&segs[0].1[0..8], &2u64.to_le_bytes());
        assert_eq!(&segs[0].1[8..16], &1u64.to_le_bytes());
    }

    #[test]
    fn segments_stay_within_a_block_and_wrap() {
        let mut j = Journal::new(std::vec![1 << 20, 5 << 20], 4096, 512, 1);
        // 7 sectors, then 3 more: one fits in the first block, the rest
        // go to the second.
        for n in 0..7 * 15 {
            j.block(blk(n));
        }
        assert_eq!(j.take().len(), 1);
        for n in 0..3 * 15 {
            j.block(blk(n));
        }
        let segs = j.take();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].0, (1 << 20) + 7 * 512);
        assert_eq!(segs[0].1.len(), 512);
        assert_eq!(segs[1].0, 5 << 20);
        assert_eq!(segs[1].1.len(), 1024);
        // Given up, the room comes back and the ring goes round.
        let mark = j.mark().unwrap();
        j.retire(mark);
        assert!(!j.in_use());
        for n in 0..8 * 15 {
            j.block(blk(n));
        }
        let segs = j.take();
        assert_eq!(segs[0].0, (5 << 20) + 1024);
        assert_eq!(segs[1].0, 1 << 20);
        // Alone on the disk, each new segment is its own oldest.
        assert_eq!(segs[0].1[0..8], segs[0].1[8..16]);
    }

    #[test]
    fn a_checkpoint_keeps_what_came_after_its_mark() {
        let mut j = Journal::new(std::vec![0; 4], 4096, 512, 1);
        j.block(blk(0));
        j.take();
        j.op_begin();
        assert!(j.mark().is_none(), "an operation is under way");
        j.op_end();
        let mark = j.mark().unwrap();
        j.block(blk(1));
        j.take();
        j.retire(mark);
        assert!(j.in_use());
        // The segment kept is the oldest now.
        j.block(blk(2));
        let segs = j.take();
        assert_eq!(&segs[0].1[8..16], &2u64.to_le_bytes());
    }

    /// The segments FreeBSD 15.1's kernel wrote
    /// (`tests/corpus/freebsd/sujournal`), each as its sequence number,
    /// the oldest one it names, and its records.
    fn stock() -> Vec<(u64, u64, Vec<[u8; JREC_SIZE]>)> {
        const STOCK: &[u8] =
            include_bytes!("../../../../tests/corpus/freebsd/sujournal/segments.bin");
        const MTIME: i64 = 1_796_252_226;
        let mut out = Vec::new();
        let mut at = 0;
        while at < STOCK.len() {
            let head = &STOCK[at..at + JREC_SIZE];
            let seq = u64::from_le_bytes(head[0..8].try_into().unwrap());
            let oldest = u64::from_le_bytes(head[8..16].try_into().unwrap());
            let count = usize::from(u16::from_le_bytes(head[16..18].try_into().unwrap()));
            let sectors = usize::from(u16::from_le_bytes(head[18..20].try_into().unwrap()));
            assert_eq!(head[20..24], [0; 4], "jsr_crc");
            assert_eq!(head[24..32], MTIME.to_le_bytes(), "jsr_time");
            assert!(sectors >= 1 && count <= sectors * 15);
            let mut records = Vec::new();
            for sector in STOCK[at..at + sectors * 512].as_chunks::<512>().0 {
                // Every sector of a segment starts with its header.
                assert_eq!(&sector[..JREC_SIZE], head);
                for r in sector[JREC_SIZE..].as_chunks::<JREC_SIZE>().0 {
                    if records.len() < count {
                        records.push(*r);
                    }
                }
            }
            out.push((seq, oldest, records));
            at += sectors * 512;
        }
        out
    }

    fn reference(b: &[u8; JREC_SIZE]) -> RefRec {
        RefRec {
            op: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            ino: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            parent: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            nlink: u16::from_le_bytes(b[12..14].try_into().unwrap()),
            mode: u16::from_le_bytes(b[14..16].try_into().unwrap()),
            diroff: u64::from_le_bytes(b[16..24].try_into().unwrap()),
        }
    }

    fn block(b: &[u8; JREC_SIZE]) -> BlkRec {
        BlkRec {
            op: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            ino: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            blkno: u64::from_le_bytes(b[8..16].try_into().unwrap()),
            lbn: i64::from_le_bytes(b[16..24].try_into().unwrap()),
            frags: u16::from_le_bytes(b[24..26].try_into().unwrap()),
            oldfrags: u16::from_le_bytes(b[26..28].try_into().unwrap()),
        }
    }

    /// The records here are laid out as FreeBSD's kernel lays its own
    /// out: each of its records, read by its fields and written back, is
    /// the same bytes up to its last field (FreeBSD leaves what follows
    /// as its memory was).
    #[test]
    fn records_are_laid_out_as_freebsd_writes_them() {
        let segments = stock();
        assert_eq!(segments.len(), 9);
        let mut seen = [0; 5];
        for (_, _, records) in &segments {
            for r in records {
                let op = u32::from_le_bytes(r[0..4].try_into().unwrap());
                let (ours, fields) = match op {
                    JOP_ADDREF | JOP_REMREF => (reference(r).encode(), 24),
                    JOP_NEWBLK | JOP_FREEBLK => (block(r).encode(), 28),
                    _ => panic!("a record of kind {op}"),
                };
                assert_eq!(ours[..fields], r[..fields]);
                assert_eq!(ours[fields..], [0; JREC_SIZE][fields..]);
                seen[op as usize] += 1;
            }
        }
        assert_eq!(seen, [0, 8, 2, 25, 0]);
    }

    /// What FreeBSD records for a `mkdir`, a rename, a link, and a
    /// removal is what the operations here record (`ops.rs`): the link
    /// count before each change, `.` and `..` at their offsets, and an
    /// indirect block under the number `fsck_ffs` knows it by.
    #[test]
    fn freebsd_records_the_counts_and_offsets_used_here() {
        let segments = stock();
        let dir = 0o040_755;
        let file = 0o100_644;
        let add = |ino, parent, nlink, mode, diroff| {
            RefRec {
                op: JOP_ADDREF,
                ino,
                parent,
                nlink,
                mode,
                diroff,
            }
            .encode()
        };
        let remove = |ino, parent, nlink, diroff| {
            RefRec {
                op: JOP_REMREF,
                ino,
                parent,
                nlink,
                mode: file,
                diroff,
            }
            .encode()
        };
        // `mkdir d` in the root (which had 3 links), then `d/x`.
        let made = &segments[3].2;
        assert_eq!(made[1], add(6528, 2, 0, dir, 52));
        assert_eq!(made[2], add(2, 6528, 3, dir, DOTDOT_OFFSET));
        assert_eq!(made[3], add(6528, 6528, 1, dir, DOT_OFFSET));
        assert_eq!(made[4], add(6529, 6528, 0, file, 24));
        // `mv d/x d/y`: the new name with the count before it, the old
        // one with the count that includes the new.
        assert_eq!(segments[4].2[0], add(6529, 6528, 1, file, 36));
        assert_eq!(segments[4].2[1], remove(6529, 6528, 2, 24));
        // `ln d/y z`, `rm d/y`.
        assert_eq!(segments[5].2[0], add(6529, 2, 1, file, 64));
        assert_eq!(segments[6].2[0], remove(6529, 6528, 2, 36));
        // The file of 20 blocks: twelve, the indirect block (numbered
        // minus the first block it maps), eight more.
        let blocks: Vec<BlkRec> = segments[1].2.iter().map(block).collect();
        assert_eq!(blocks.len(), 21);
        assert!(
            blocks
                .iter()
                .all(|b| b.op == JOP_NEWBLK && b.ino == 5 && b.frags == 8)
        );
        let lbns: Vec<i64> = blocks.iter().map(|b| b.lbn).collect();
        let want: Vec<i64> = (0..12).chain([-12]).chain(12..20).collect();
        assert_eq!(lbns, want);
    }

    /// A segment written here is, byte for byte, the one FreeBSD wrote
    /// for the same records (but for the numbers of the segments, and
    /// what FreeBSD left after two records' last fields).
    #[test]
    fn a_segment_is_written_as_freebsd_writes_it() {
        const STOCK: &[u8] =
            include_bytes!("../../../../tests/corpus/freebsd/sujournal/segments.bin");
        let segments = stock();
        let mut j = Journal::new(std::vec![0; 4], 32768, 512, 1_796_252_226);
        // The 21 records of FreeBSD's second segment, in two sectors.
        for r in &segments[1].2 {
            j.block(block(r));
        }
        let out = j.take();
        assert_eq!(out.len(), 1);
        let ours = &out[0].1;
        let theirs = &STOCK[512..1536];
        assert_eq!(ours.len(), theirs.len());
        for (a, b) in ours
            .as_chunks::<512>()
            .0
            .iter()
            .zip(theirs.as_chunks::<512>().0)
        {
            // `jsr_seq` and `jsr_oldest` are this journal's own.
            assert_eq!(a[16..], b[16..]);
        }
    }

    #[test]
    fn a_full_journal_writes_over_nothing_and_says_so() {
        let mut j = Journal::new(std::vec![0, 1 << 20], 4096, 512, 1);
        for n in 0..8 * 15 {
            j.block(blk(n));
        }
        assert!(!j.wants_checkpoint(0));
        assert!(j.wants_checkpoint(1));
        assert_eq!(j.take().len(), 1);
        let before = j.mark().unwrap();
        for n in 0..6 * 15 {
            j.block(blk(n));
        }
        assert!(j.wants_checkpoint(0) && !j.doomed());
        // The last eighth is too near the end.
        j.block(blk(0));
        assert!(j.doomed());
        for n in 0..3 * 15 {
            j.block(blk(n));
        }
        // Eight sectors are left and ten are wanted: the first eight go
        // out, the rest stay.
        let segs = j.take();
        assert_eq!(segs.len(), 1);
        assert_eq!(&segs[0].1[8..16], &1u64.to_le_bytes());
        assert!(j.has_pending());
        assert!(j.take().is_empty());
        // A checkpoint makes room again.
        j.retire(before);
        let segs = j.take();
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].0, 0);
        assert_eq!(&segs[0].1[8..16], &2u64.to_le_bytes());
        assert!(!j.has_pending());
    }
}
