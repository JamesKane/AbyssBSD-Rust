// SPDX-License-Identifier: BSD-2-Clause
//! Cylinder groups (`struct cg`): the header, the inode and fragment
//! bitmaps, the cluster map and summary, and the check-hash, with the
//! accounting FreeBSD keeps exactly (fsck rebuilds and compares it).
//!
//! Behavior reference: sys/ufs/ffs/fs.h (`struct cg`), sys/ufs/ffs/
//! ffs_subr.c (`ffs_isblock` and its relatives, `ffs_fragacct`,
//! `ffs_clusteracct`), sys/ufs/ffs/ffs_alloc.c (`ffs_mapsearch`,
//! `ffs_ckhash_cg`).

use crate::sb::{CK_CYLGRP, Superblock};
use crate::{Error, count32, idx};

/// `CG_MAGIC`.
pub const MAGIC: u32 = 0x0009_0255;

/// Field offsets in `struct cg` (checked against FreeBSD 15.1's headers).
mod off {
    pub(super) const MAGIC: usize = 4;
    pub(super) const CGX: usize = 12;
    pub(super) const CS: usize = 24;
    pub(super) const ROTOR: usize = 40;
    pub(super) const FROTOR: usize = 44;
    pub(super) const IROTOR: usize = 48;
    pub(super) const FRSUM: usize = 52;
    pub(super) const IUSEDOFF: usize = 92;
    pub(super) const FREEOFF: usize = 96;
    pub(super) const CLUSTERSUMOFF: usize = 104;
    pub(super) const CLUSTEROFF: usize = 108;
    pub(super) const NCLUSTERBLKS: usize = 112;
    pub(super) const NIBLK: usize = 116;
    pub(super) const INITEDIBLK: usize = 120;
    pub(super) const CKHASH: usize = 132;
}

/// A group's summary counts (`struct csum`), as the group header and the
/// superblock's summary array both keep them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Csum {
    pub ndir: i32,
    pub nbfree: i32,
    pub nifree: i32,
    pub nffree: i32,
}

impl Csum {
    /// Decodes the 16 bytes at `b`.
    #[must_use]
    pub fn read(b: &[u8]) -> Self {
        let i = |at: usize| i32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        Self {
            ndir: i(0),
            nbfree: i(4),
            nifree: i(8),
            nffree: i(12),
        }
    }

    /// Encodes into the 16 bytes at `b`.
    pub fn write(&self, b: &mut [u8]) {
        b[0..4].copy_from_slice(&self.ndir.to_le_bytes());
        b[4..8].copy_from_slice(&self.nbfree.to_le_bytes());
        b[8..12].copy_from_slice(&self.nifree.to_le_bytes());
        b[12..16].copy_from_slice(&self.nffree.to_le_bytes());
    }
}

/// A cylinder group's bytes, decoded in place.
pub(crate) struct Cg<'a> {
    b: &'a mut [u8],
    frag: u32,
    contigsumsize: u32,
}

/// Checks a group read at `cg`: its magic, its index, and its check-hash
/// if the file system keeps them (FreeBSD's `ffs_getcg`).
pub fn verify(sb: &Superblock, b: &[u8], cg: u32) -> Result<(), Error> {
    check(sb, b, cg, true)
}

/// As [`verify`], the check-hash left out when not `hashed` (a device
/// that checks it as it reads from the disk, [`BlockIo::hashes_groups`]).
///
/// [`BlockIo::hashes_groups`]: crate::BlockIo::hashes_groups
pub(crate) fn check(sb: &Superblock, b: &[u8], cg: u32, hashed: bool) -> Result<(), Error> {
    if b.len() < 168 {
        return Err(Error::Corrupt("cylinder group size"));
    }
    let u = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
    if u(off::MAGIC) != MAGIC || u(off::CGX) != cg {
        return Err(Error::Corrupt("cylinder group header"));
    }
    if hashed && sb.metackhash & CK_CYLGRP != 0 && ckhash(sb, b) != u(off::CKHASH) {
        return Err(Error::Integrity("cylinder group check-hash"));
    }
    // The maps must lie inside.
    let len = b.len();
    let fits = |at: usize, bytes: usize| at.checked_add(bytes).is_some_and(|e| e <= len);
    let ok = fits(idx(u(off::IUSEDOFF)), idx(sb.ipg).div_ceil(8))
        && fits(idx(u(off::FREEOFF)), idx(sb.fpg).div_ceil(8))
        && (sb.contigsumsize == 0
            || (fits(idx(u(off::CLUSTERSUMOFF)), 4 * (idx(sb.contigsumsize) + 1))
                && fits(
                    idx(u(off::CLUSTEROFF)),
                    idx(u(off::NCLUSTERBLKS)).div_ceil(8),
                )));
    if ok {
        Ok(())
    } else {
        Err(Error::Corrupt("cylinder group maps"))
    }
}

/// The check-hash of group bytes `b`, with the hash field taken as zero
/// (FreeBSD's `ffs_ckhash_cg`).
fn ckhash(sb: &Superblock, b: &[u8]) -> u32 {
    let crc32c = sb.crc32c.0;
    let crc = crc32c(!0, &b[..off::CKHASH]);
    let crc = crc32c(crc, &[0; 4]);
    crc32c(crc, &b[off::CKHASH + 4..])
}

/// Recomputes a changed group's check-hash, if the file system keeps them
/// (FreeBSD sets it as the group goes to the disk).
pub fn update_ckhash(sb: &Superblock, b: &mut [u8]) {
    if sb.metackhash & CK_CYLGRP != 0 {
        let h = ckhash(sb, b);
        b[off::CKHASH..off::CKHASH + 4].copy_from_slice(&h.to_le_bytes());
    }
}

impl<'a> Cg<'a> {
    pub(crate) fn new(sb: &Superblock, b: &'a mut [u8]) -> Self {
        Self {
            b,
            frag: sb.frag,
            contigsumsize: sb.contigsumsize,
        }
    }

    fn u32(&self, at: usize) -> u32 {
        u32::from_le_bytes([self.b[at], self.b[at + 1], self.b[at + 2], self.b[at + 3]])
    }

    fn set_u32(&mut self, at: usize, v: u32) {
        self.b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn add_i32(&mut self, at: usize, d: i32) {
        let v = self.u32(at).cast_signed();
        self.set_u32(at, v.wrapping_add(d).cast_unsigned());
    }

    pub(crate) fn cs(&self) -> Csum {
        Csum::read(&self.b[off::CS..off::CS + 16])
    }

    pub(crate) fn add_nbfree(&mut self, d: i32) {
        self.add_i32(off::CS + 4, d);
    }

    pub(crate) fn add_nifree(&mut self, d: i32) {
        self.add_i32(off::CS + 8, d);
    }

    pub(crate) fn add_nffree(&mut self, d: i32) {
        self.add_i32(off::CS + 12, d);
    }

    pub(crate) fn add_ndir(&mut self, d: i32) {
        self.add_i32(off::CS, d);
    }

    pub(crate) fn rotor(&self) -> u32 {
        self.u32(off::ROTOR)
    }

    pub(crate) fn set_rotor(&mut self, v: u32) {
        self.set_u32(off::ROTOR, v);
    }

    pub(crate) fn set_frotor(&mut self, v: u32) {
        self.set_u32(off::FROTOR, v);
    }

    pub(crate) fn frotor(&self) -> u32 {
        self.u32(off::FROTOR)
    }

    pub(crate) fn irotor(&self) -> u32 {
        self.u32(off::IROTOR)
    }

    pub(crate) fn set_irotor(&mut self, v: u32) {
        self.set_u32(off::IROTOR, v);
    }

    pub(crate) fn frsum(&self, i: u32) -> i32 {
        self.u32(off::FRSUM + 4 * idx(i)).cast_signed()
    }

    pub(crate) fn add_frsum(&mut self, i: u32, d: i32) {
        self.add_i32(off::FRSUM + 4 * idx(i), d);
    }

    pub(crate) fn niblk(&self) -> u32 {
        self.u32(off::NIBLK)
    }

    pub(crate) fn initediblk(&self) -> u32 {
        self.u32(off::INITEDIBLK)
    }

    pub(crate) fn set_initediblk(&mut self, v: u32) {
        self.set_u32(off::INITEDIBLK, v);
    }

    // Bitmaps.

    fn bit(&self, map: usize, i: u32) -> bool {
        self.b[map + idx(i / 8)] & (1 << (i % 8)) != 0
    }

    fn set_bit(&mut self, map: usize, i: u32, on: bool) {
        let byte = &mut self.b[map + idx(i / 8)];
        if on {
            *byte |= 1 << (i % 8);
        } else {
            *byte &= !(1 << (i % 8));
        }
    }

    fn freeoff(&self) -> usize {
        idx(self.u32(off::FREEOFF))
    }

    fn iusedoff(&self) -> usize {
        idx(self.u32(off::IUSEDOFF))
    }

    /// Whether fragment `f` (in the group) is free.
    pub(crate) fn frag_free(&self, f: u32) -> bool {
        self.bit(self.freeoff(), f)
    }

    pub(crate) fn set_frag_free(&mut self, f: u32, free: bool) {
        let m = self.freeoff();
        self.set_bit(m, f, free);
    }

    pub(crate) fn inode_used(&self, i: u32) -> bool {
        self.bit(self.iusedoff(), i)
    }

    pub(crate) fn set_inode_used(&mut self, i: u32, used: bool) {
        let m = self.iusedoff();
        self.set_bit(m, i, used);
    }

    /// The first free inode at or after `from` (a byte's worth at a time,
    /// as FreeBSD's `memcchr` scan), wrapping to the start.
    pub(crate) fn find_free_inode(
        &self,
        from: u32,
        ipg: u32,
        mut may: impl FnMut(u32) -> bool,
    ) -> Option<u32> {
        let map = self.iusedoff();
        let bytes = ipg.div_ceil(8);
        let start = from / 8;
        (start..bytes)
            .chain(0..=start.min(bytes.saturating_sub(1)))
            .find_map(|i| {
                let mut free = !self.b[map + idx(i)];
                while free != 0 {
                    let n = i * 8 + free.trailing_zeros();
                    if n < ipg && may(n) {
                        return Some(n);
                    }
                    free &= free - 1;
                }
                None
            })
    }

    // Whole blocks, by block number in the group (`ffs_isblock` and
    // relatives).

    /// The free-fragment bits of the block starting at fragment `bbase`
    /// (`blkmap`).
    pub(crate) fn blkmap(&self, bbase: u32) -> u32 {
        let byte = u32::from(self.b[self.freeoff() + idx(bbase / 8)]);
        (byte >> (bbase % 8)) & (0xff >> (8 - self.frag))
    }

    pub(crate) fn is_block(&self, h: u32) -> bool {
        self.blkmap(h * self.frag) == (0xff >> (8 - self.frag))
    }

    pub(crate) fn is_free_block(&self, h: u32) -> bool {
        self.blkmap(h * self.frag) == 0
    }

    fn set_block_bits(&mut self, h: u32, free: bool) {
        for f in h * self.frag..(h + 1) * self.frag {
            self.set_frag_free(f, free);
        }
    }

    pub(crate) fn clr_block(&mut self, h: u32) {
        self.set_block_bits(h, false);
    }

    pub(crate) fn set_block(&mut self, h: u32) {
        self.set_block_bits(h, true);
    }

    /// Adds `cnt` to the fragment summary for each maximal run of free
    /// fragments, shorter than a block, in a block's map `fragmap`
    /// (`ffs_fragacct`).
    pub(crate) fn fragacct(&mut self, fragmap: u32, cnt: i32) {
        let mut run = 0;
        for i in 0..=self.frag {
            if i < self.frag && fragmap & (1 << i) != 0 {
                run += 1;
            } else {
                if run > 0 && run < self.frag {
                    self.add_frsum(run, cnt);
                }
                run = 0;
            }
        }
    }

    /// Updates the cluster map and summary for block `blkno` being freed
    /// (`cnt` 1) or allocated (-1) (`ffs_clusteracct`).
    pub(crate) fn clusteracct(&mut self, blkno: u32, cnt: i32) {
        if self.contigsumsize == 0 {
            return;
        }
        let map = idx(self.u32(off::CLUSTEROFF));
        let sum = idx(self.u32(off::CLUSTERSUMOFF));
        let nblks = self.u32(off::NCLUSTERBLKS);
        self.set_bit(map, blkno, cnt > 0);
        let max = self.contigsumsize;
        let end = (blkno + 1 + max).min(nblks);
        let forw = (blkno + 1..end).take_while(|&i| self.bit(map, i)).count();
        let forw = count32(forw);
        let back = (blkno.saturating_sub(max)..blkno)
            .rev()
            .take_while(|&i| self.bit(map, i))
            .count();
        let back = count32(back);
        let total = (back + forw + 1).min(max);
        self.add_i32(sum + 4 * idx(total), cnt);
        if back > 0 {
            self.add_i32(sum + 4 * idx(back), -cnt);
        }
        if forw > 0 {
            self.add_i32(sum + 4 * idx(forw), -cnt);
        }
    }

    /// Finds a run of exactly `allocsiz` free fragments, bounded by used
    /// ones or the block's edge, from the byte holding fragment `start` on,
    /// wrapping (FreeBSD's `ffs_mapsearch`); sets the fragment rotor.
    pub(crate) fn mapsearch(&mut self, start: u32, allocsiz: u32, fpg: u32) -> Option<u32> {
        let map = &self.b[self.freeoff()..];
        let (base, bno) = search(map, self.frag, start, allocsiz, fpg)?;
        self.set_frotor(base);
        Some(bno)
    }
}

/// [`Cg::mapsearch`]'s search of free map `map`: the byte the run was
/// found in (as a fragment number), and the run's first fragment.
fn search(map: &[u8], frag: u32, start: u32, allocsiz: u32, fpg: u32) -> Option<(u32, u32)> {
    let bytes = fpg.div_ceil(8);
    let first = (start / 8).min(bytes.saturating_sub(1));
    let want = RUN_BIT.get(idx(allocsiz)).copied().unwrap_or(0);
    for (lo, hi) in [(first, bytes), (0, first + 1)] {
        let hi = hi.min(count32(map.len()));
        let found = if frag == 8 {
            // A byte is one block: `scanc` over the run table, a word at
            // a time past words with nothing free.
            scan_blocks(&map[idx(lo)..idx(hi)], want).map(|at| lo + count32(at))
        } else {
            scan_small(map, frag, lo, hi, allocsiz, fpg)
        };
        if let Some(byte) = found {
            let base = byte * 8;
            let bits = u32::from(map[idx(byte)]);
            let bno = if frag == 8 {
                base + exact_run(bits, 8, allocsiz)?
            } else {
                // `scan_small` found the block; its run again.
                small_run(bits, frag, base, allocsiz, fpg)?
            };
            return Some((base, bno));
        }
    }
    None
}

/// The first byte of `map` whose block has a run `want` asks for
/// (`scanc(len, cp, fragtbl[8], mask)`).
fn scan_blocks(map: &[u8], want: u8) -> Option<usize> {
    let (head, rest) = map.split_at(map.len().min(map.as_ptr().align_offset(8)));
    let hit = |b: &u8| RUNS[usize::from(*b)] & want != 0;
    if let Some(i) = head.iter().position(hit) {
        return Some(i);
    }
    let mut at = head.len();
    let (words, tail) = rest.as_chunks::<8>();
    for w in words {
        // Nothing free in eight blocks: a full group's map is mostly so.
        if *w != [0; 8]
            && let Some(i) = w.iter().position(hit)
        {
            return Some(at + i);
        }
        at += 8;
    }
    tail.iter().position(hit).map(|i| at + i)
}

/// The byte, from `lo` to `hi`, holding a block (of several small ones a
/// byte) with a run of exactly `allocsiz` free fragments.
fn scan_small(map: &[u8], frag: u32, lo: u32, hi: u32, allocsiz: u32, fpg: u32) -> Option<u32> {
    (lo..hi)
        .find(|&byte| small_run(u32::from(map[idx(byte)]), frag, byte * 8, allocsiz, fpg).is_some())
}

/// In map byte `bits` (fragments `base` on), the first fragment of a
/// block's run of exactly `allocsiz` free fragments.
fn small_run(bits: u32, frag: u32, base: u32, allocsiz: u32, fpg: u32) -> Option<u32> {
    let mask = 0xff_u32 >> (8 - frag);
    let mut bno = base;
    while bno < base + 8 {
        let block = (bits >> (bno % 8)) & mask;
        if bno + frag <= fpg
            && let Some(pos) = exact_run(block, frag, allocsiz)
        {
            return Some(bno + pos);
        }
        bno += frag;
    }
    None
}

/// For each byte of a block's free map, the lengths of the runs of free
/// fragments it holds, bounded by used ones or the edges: bit `n - 1` for
/// a run of `n` (FreeBSD's `fragtbl`). A block's map has only its `frag`
/// low bits, so the edges fall where they should.
static RUNS: [u8; 256] = runs_table();

/// The bit [`RUNS`] has for a run of each length (none for 0 or past 8).
const RUN_BIT: [u8; 9] = [0, 1, 2, 4, 8, 16, 32, 64, 128];

const fn runs_table() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut v = 0;
    while v < 256 {
        let mut runs = 0u8;
        let mut len = 0;
        let mut bit = 0;
        while bit <= 8 {
            if bit < 8 && v & (1 << bit) != 0 {
                len += 1;
            } else {
                if len > 0 {
                    runs |= 1 << (len - 1);
                }
                len = 0;
            }
            bit += 1;
        }
        t[v] = runs;
        v += 1;
    }
    t
}

/// Where a run of exactly `len` set bits, bounded by clear bits or the
/// edges, starts among the low `frag` bits of `map`.
fn exact_run(map: u32, frag: u32, len: u32) -> Option<u32> {
    let mut pos = 0;
    while pos < frag {
        if map & (1 << pos) == 0 {
            pos += 1;
            continue;
        }
        let run = count32((pos..frag).take_while(|&i| map & (1 << i) != 0).count());
        if run == len {
            return Some(pos);
        }
        pos += run;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{RUN_BIT, RUNS, exact_run, idx, search};

    /// The search as it was, byte by byte: what the word-wise scan must
    /// agree with.
    fn search_ref(
        map: &[u8],
        frag: u32,
        start: u32,
        allocsiz: u32,
        fpg: u32,
    ) -> Option<(u32, u32)> {
        let bytes = fpg.div_ceil(8);
        let first = (start / 8).min(bytes.saturating_sub(1));
        let want = RUN_BIT.get(idx(allocsiz)).copied().unwrap_or(0);
        let mask = 0xff_u32 >> (8 - frag);
        for (lo, hi) in [(first, bytes), (0, first + 1)] {
            for byte in lo..hi {
                let bits = u32::from(map[idx(byte)]);
                if RUNS[idx(bits)] & want == 0 && frag == 8 {
                    continue;
                }
                let base = byte * 8;
                let mut bno = base;
                while bno < base + 8 {
                    let block = (bits >> (bno % 8)) & mask;
                    if bno + frag <= fpg
                        && let Some(pos) = exact_run(block, frag, allocsiz)
                    {
                        return Some((base, bno + pos));
                    }
                    bno += frag;
                }
            }
        }
        None
    }

    #[test]
    fn word_scan_agrees_with_the_byte_scan() {
        let mut seed = 0x9e37_79b9_u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..4000 {
            let frag = [8, 4, 2, 1][round % 4];
            let bytes = 1 + rnd() as usize % 300;
            let fpg = u32::try_from(bytes * 8).unwrap();
            // Mostly full maps, as a busy group's, with a few free runs.
            let mut map = alloc::vec![0u8; bytes + 7];
            for b in map.iter_mut().take(bytes) {
                *b = match rnd() % 10 {
                    0..=6 => 0,
                    7 => 0xff,
                    _ => u8::try_from(rnd() & 0xff).unwrap(),
                };
            }
            // Any alignment of the map in memory.
            let off = rnd() as usize % 8;
            let mut buf = alloc::vec![0u8; off];
            buf.extend_from_slice(&map[..bytes]);
            let map = &buf[off..];
            for _ in 0..4 {
                let start = rnd() % fpg;
                let allocsiz = 1 + rnd() % frag;
                assert_eq!(
                    search(map, frag, start, allocsiz, fpg),
                    search_ref(map, frag, start, allocsiz, fpg),
                    "frag {frag} bytes {bytes} start {start} size {allocsiz}"
                );
            }
        }
    }

    #[test]
    fn runs_table_matches_exact_run() {
        assert_eq!(RUNS[0], 0);
        assert_eq!(RUNS[0xff], 1 << 7);
        // Runs of 3 (bits 1..=3) and 2 (bits 5..=6).
        assert_eq!(RUNS[0b0110_1110], 0b110);
        for map in 0..256u32 {
            for len in 1..=8 {
                let has = RUNS[map as usize] & (1 << (len - 1)) != 0;
                assert_eq!(has, exact_run(map, 8, len).is_some(), "{map:#x} {len}");
            }
        }
    }
}
