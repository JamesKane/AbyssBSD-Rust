// SPDX-License-Identifier: BSD-2-Clause
//! Directory blocks (`struct direct`): entries packed in 512-byte chunks
//! that none crosses, each with its inode, record length, type, and name.

use crate::journal::{JOP_ADDREF, JOP_REMREF};
use crate::softdep::{Gone, Id, Removal};
use crate::{Error, count32};

/// A directory chunk (`DIRBLKSIZ`).
pub const DIRBLKSIZ: usize = 512;
/// The longest name (`UFS_MAXNAMLEN`).
pub const MAXNAMLEN: usize = 255;
/// The header before the name: inode, record length, type, name length.
const HEADER: usize = 8;

/// One directory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry<'a> {
    pub ino: u32,
    /// `DT_*`.
    pub kind: u8,
    pub name: &'a [u8],
    /// The byte offset of this entry in the directory, and of the next.
    pub offset: u64,
    pub next: u64,
}

/// The space an entry with an `n`-byte name needs (`DIRSIZ`).
#[must_use]
pub const fn dirsiz(n: usize) -> usize {
    (HEADER + n + 1 + 3) & !3
}

/// Calls `f` with each live entry of directory block `block`, which
/// starts at byte `base` of the directory, from chunk offset `skip` on,
/// until it returns false. A malformed entry is an error (FreeBSD's
/// `ufs_dirbadentry`), as is a block that is not whole chunks.
pub(crate) fn entries(
    block: &[u8],
    base: u64,
    skip: usize,
    f: &mut dyn FnMut(DirEntry<'_>) -> bool,
) -> Result<(), Error> {
    if !block.len().is_multiple_of(DIRBLKSIZ) {
        return Err(Error::Corrupt("directory size"));
    }
    let mut at = skip;
    while at < block.len() {
        let room = DIRBLKSIZ - at % DIRBLKSIZ;
        let e = &block[at..at + room];
        let ino = u32::from_le_bytes([e[0], e[1], e[2], e[3]]);
        let reclen = usize::from(u16::from_le_bytes([e[4], e[5]]));
        let kind = e[6];
        let namlen = usize::from(e[7]);
        if reclen == 0 || reclen % 4 != 0 || reclen > room {
            return Err(Error::Corrupt("directory entry length"));
        }
        let next = at + reclen;
        if ino != 0 {
            if namlen > MAXNAMLEN || dirsiz(namlen) > reclen {
                return Err(Error::Corrupt("directory entry name length"));
            }
            let name = &e[HEADER..HEADER + namlen];
            if name.contains(&0) || e[HEADER + namlen] != 0 {
                return Err(Error::Corrupt("directory entry name"));
            }
            let entry = DirEntry {
                ino,
                kind,
                name,
                offset: base + crate::len64(at),
                next: base + crate::len64(next),
            };
            if !f(entry) {
                return Ok(());
            }
        }
        at = next;
    }
    Ok(())
}

/// A slot found while scanning a directory: where its block is, where
/// the entry is in the block, and its fields.
struct Slot {
    /// The entry's byte offset in the directory.
    offset: u64,
    addr: u64,
    bsz: usize,
    at: usize,
    ino: u32,
    reclen: usize,
    namlen: usize,
    /// The entry before it in its chunk, if any.
    prev: Option<usize>,
}

/// For the journal: an inode's links before an entry naming it is made or
/// removed (those in effect, FreeBSD's `i_effnlink`), and its mode.
#[derive(Clone, Copy, Debug)]
pub struct Links {
    pub nlink: u16,
    pub mode: u16,
}

/// The largest free slot of directory chunk `chunk`, leaving out the
/// empty slots (at their byte in it) that `held` says are not free yet,
/// and the first of those.
fn most_free(chunk: &[u8], mut held: impl FnMut(usize) -> bool) -> (usize, Option<usize>) {
    let mut most = 0;
    let mut first_held = None;
    let mut at = 0;
    while at + HEADER <= chunk.len() {
        let ino = u32::from_le_bytes([chunk[at], chunk[at + 1], chunk[at + 2], chunk[at + 3]]);
        let reclen = usize::from(u16::from_le_bytes([chunk[at + 4], chunk[at + 5]]));
        if reclen == 0 {
            break;
        }
        if ino == 0 && held(at) {
            first_held.get_or_insert(at);
        } else {
            let used = if ino == 0 {
                0
            } else {
                dirsiz(usize::from(chunk[at + 7]))
            };
            most = most.max(reclen.saturating_sub(used));
        }
        at += reclen;
    }
    (most, first_held)
}

/// Writes an entry at `at` of block bytes `b`.
fn put_entry(b: &mut [u8], at: usize, ino: u32, reclen: usize, kind: u8, name: &[u8]) {
    b[at..at + 4].copy_from_slice(&ino.to_le_bytes());
    b[at + 4..at + 6].copy_from_slice(&reclen16(reclen).to_le_bytes());
    b[at + 6] = kind;
    // Names are checked to fit (at most `MAXNAMLEN`).
    b[at + 7] = u8::try_from(name.len()).unwrap_or(u8::MAX);
    b[at + HEADER..at + HEADER + name.len()].copy_from_slice(name);
    let end = at + dirsiz(name.len());
    b[at + HEADER + name.len()..end].fill(0);
}

/// Makes every chunk of `b` from byte `from` on an empty one. A directory
/// grows into them with no allocation, so nothing would order the block's
/// write before the size in the inode: they are valid from the start
/// instead (FreeBSD's `ufs_direnter`: "ensure that the entire newly
/// allocated block is a valid directory so that future growth within the
/// block does not have to ensure that the block is written before the
/// inode").
fn empty_chunks(b: &mut [u8], from: usize) {
    for at in (from..b.len()).step_by(DIRBLKSIZ) {
        b[at..at + HEADER].fill(0);
        b[at + 4..at + 6].copy_from_slice(&reclen16(DIRBLKSIZ).to_le_bytes());
    }
}

/// The `DT_*` type of a file of `mode`.
#[must_use]
pub fn dtype_of(mode: u16) -> u8 {
    match mode & 0o170_000 {
        0o010_000 => 1,
        0o020_000 => 2,
        0o040_000 => 4,
        0o060_000 => 6,
        0o100_000 => 8,
        0o120_000 => 10,
        0o140_000 => 12,
        0o160_000 => 14,
        _ => 0,
    }
}

/// A record length (at most `DIRBLKSIZ`) as stored.
fn reclen16(len: usize) -> u16 {
    u16::try_from(len).unwrap_or(u16::MAX)
}

fn check_name(name: &[u8]) -> Result<(), Error> {
    if name.len() > MAXNAMLEN {
        return Err(Error::NameTooLong);
    }
    if name.is_empty() || name.contains(&0) || name.contains(&b'/') {
        return Err(Error::Corrupt("directory entry name"));
    }
    Ok(())
}

impl<B: crate::BlockIo> crate::Ufs<B> {
    /// Calls `f` with every entry (free ones too) of directory `dir`, in
    /// order, until it returns true; returns the slot it stopped at.
    fn scan(
        &self,
        cx: &B::Cx,
        dir: &crate::Inode,
        f: impl FnMut(&Slot, &[u8]) -> bool,
    ) -> Result<Option<Slot>, Error> {
        self.scan_range(cx, dir, 0, dir.size, f)
    }

    /// [`Self::scan`] over chunk `c` alone.
    fn scan_chunk(
        &self,
        cx: &B::Cx,
        dir: &crate::Inode,
        c: u64,
        f: impl FnMut(&Slot, &[u8]) -> bool,
    ) -> Result<Option<Slot>, Error> {
        let chunk = crate::len64(DIRBLKSIZ);
        self.scan_range(cx, dir, c * chunk, (c + 1) * chunk, f)
    }

    /// [`Self::scan`] over the chunks in bytes `[from, to)` of `dir`
    /// (chunk boundaries).
    fn scan_range(
        &self,
        cx: &B::Cx,
        dir: &crate::Inode,
        from: u64,
        to: u64,
        mut f: impl FnMut(&Slot, &[u8]) -> bool,
    ) -> Result<Option<Slot>, Error> {
        let sb = &self.sb;
        let bsize = u64::from(sb.bsize);
        let to = to.min(dir.size);
        let mut lbn = from / bsize;
        while lbn * bsize < to {
            let bsz = crate::idx(sb.block_size(dir.size, lbn));
            let addr = self.bmap(cx, dir, lbn)?;
            if addr == 0 {
                return Err(Error::Corrupt("hole in a directory"));
            }
            let base = lbn * bsize;
            let limit = crate::idx64(to - base).min(bsz);
            let start = crate::idx64(from.saturating_sub(base));
            let mut found = Ok(None);
            self.io
                .read(cx, addr * u64::from(sb.fsize), bsz, &mut |b| {
                    let mut at = start;
                    let mut prev = None;
                    while at < limit {
                        if at.is_multiple_of(DIRBLKSIZ) {
                            prev = None;
                        }
                        let room = DIRBLKSIZ - at % DIRBLKSIZ;
                        let reclen = usize::from(u16::from_le_bytes([b[at + 4], b[at + 5]]));
                        if reclen == 0 || reclen % 4 != 0 || reclen > room {
                            found = Err(Error::Corrupt("directory entry length"));
                            return;
                        }
                        let slot = Slot {
                            offset: base + crate::len64(at),
                            addr,
                            bsz,
                            at,
                            ino: u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]),
                            reclen,
                            namlen: usize::from(b[at + 7]),
                            prev,
                        };
                        let name_end = (at + HEADER + slot.namlen).min(at + reclen);
                        if f(&slot, &b[at + HEADER..name_end]) {
                            found = Ok(Some(slot));
                            return;
                        }
                        prev = Some(at);
                        at += reclen;
                    }
                })?;
            if let Some(s) = found? {
                return Ok(Some(s));
            }
            lbn += 1;
        }
        Ok(None)
    }

    /// The live entry `name` of directory `dir`: in its chunk alone if
    /// the directory has an index.
    fn find_entry(
        &self,
        cx: &B::Cx,
        dir: &crate::Inode,
        name: &[u8],
    ) -> Result<Option<Slot>, Error> {
        if let Some(h) = &dir.dirhash {
            let Some(&(_, offset)) = h.names.get(name) else {
                return Ok(None);
            };
            let c = offset / crate::len64(DIRBLKSIZ);
            return self.scan_chunk(cx, dir, c, |s, n| s.ino != 0 && n == name);
        }
        self.scan(cx, dir, |s, n| s.ino != 0 && n == name)
    }

    /// Indexes directory `dir` (FreeBSD's `ufsdirhash_build`) if it has
    /// no index yet and holds at least `min` bytes (the kernel passes
    /// [`crate::dirhash::MIN_SIZE`]).
    pub fn dirhash_build(&self, cx: &B::Cx, dir: &mut crate::Inode, min: u64) -> Result<(), Error> {
        if dir.dirhash.is_some() || dir.size < min {
            return Ok(());
        }
        let mut h = crate::dirhash::DirHash::default();
        let chunks = dir.size.div_ceil(crate::len64(DIRBLKSIZ));
        h.free = alloc::vec![0; crate::idx64(chunks)];
        let journaled = self.journaled();
        let mut held = alloc::vec::Vec::new();
        self.scan(cx, dir, |s, n| {
            let c = s.offset / crate::len64(DIRBLKSIZ);
            if s.ino == 0 && journaled && self.held_slot(cx, s) {
                held.push((c, (s.addr * u64::from(self.sb.fsize), count32(s.at))));
                return false;
            }
            let free = if s.ino == 0 {
                s.reclen
            } else {
                s.reclen - dirsiz(s.namlen)
            };
            if let Some(f) = h.free.get_mut(crate::idx64(c)) {
                *f = (*f).max(reclen16(free));
            }
            if s.ino != 0 {
                h.names.insert(n, (s.ino, s.offset));
            }
            false
        })?;
        for (c, slot) in held {
            let free = h.free.get(crate::idx64(c)).copied().unwrap_or(0);
            h.set_chunk(c, free, Some(slot));
        }
        dir.dirhash = Some(alloc::boxed::Box::new(h));
        Ok(())
    }

    /// Whether empty slot `s` still has its old entry on the disk, held
    /// there for a rename ([`crate::softdep::Deps::hold_removal`]): it
    /// is not free yet.
    fn held_slot(&self, cx: &B::Cx, s: &Slot) -> bool {
        self.entry_held(cx, s.addr * u64::from(self.sb.fsize), count32(s.at))
    }

    fn entry_held(&self, cx: &B::Cx, at: u64, off: u32) -> bool {
        self.soft(cx, |d| d.entry_pending(at, off)).unwrap_or(false)
    }

    /// [`most_free`] of the chunk that holds byte `within` of the buffer
    /// at `at` (bytes `b`), and the held slot to ask about, if any.
    fn chunk_room(
        &self,
        cx: &B::Cx,
        journaled: bool,
        b: &[u8],
        at: u64,
        within: usize,
    ) -> (u16, Option<(u64, u32)>) {
        let start = within - within % DIRBLKSIZ;
        let (most, held) = most_free(&b[start..start + DIRBLKSIZ], |off| {
            journaled && self.entry_held(cx, at, count32(start + off))
        });
        (reclen16(most), held.map(|off| (at, count32(start + off))))
    }

    /// Reads chunk `c` of indexed directory `dir` again for its room.
    fn dirhash_chunk(&self, cx: &B::Cx, dir: &mut crate::Inode, c: u64) -> Result<(), Error> {
        let sb = &self.sb;
        let offset = c * crate::len64(DIRBLKSIZ);
        let lbn = offset / u64::from(sb.bsize);
        let bsz = crate::idx(sb.block_size(dir.size, lbn));
        let within = crate::idx64(offset % u64::from(sb.bsize));
        let addr = self.bmap(cx, dir, lbn)?;
        if addr == 0 || within + DIRBLKSIZ > bsz {
            return Err(Error::Corrupt("hole in a directory"));
        }
        let at = addr * u64::from(sb.fsize);
        let journaled = self.journaled();
        let mut room = (0, None);
        self.io.read(cx, at, bsz, &mut |b| {
            room = self.chunk_room(cx, journaled, b, at, within);
        })?;
        if let Some(h) = dir.dirhash.as_mut() {
            h.set_chunk(c, room.0, room.1);
        }
        Ok(())
    }

    /// Asks about the held slots of up to `n` chunks of indexed directory
    /// `dir`, and counts as free again those that no longer are held.
    pub(crate) fn dirhash_release(
        &self,
        cx: &B::Cx,
        dir: &mut crate::Inode,
        n: usize,
    ) -> Result<(), Error> {
        for _ in 0..n {
            let Some((c, at, off)) = dir.dirhash.as_mut().and_then(|h| h.next_held()) else {
                break;
            };
            if !self.entry_held(cx, at, off) {
                self.dirhash_chunk(cx, dir, c)?;
            }
        }
        Ok(())
    }

    /// Adds entry `name` for inode `ino` of type `kind` to directory
    /// `dir_ino` (FreeBSD's `ufs_direnter`): in a free slot or the slack
    /// of an entry if one is big enough, else in a new chunk at the end.
    /// The block is written now (with soft updates, delayed, the entry
    /// waiting as `entry` says); the caller writes the directory's inode
    /// (its size may grow) and the new inode first. `links` is for the
    /// journal's record of the entry.
    #[allow(clippy::too_many_arguments)]
    pub fn dir_enter(
        &self,
        cx: &B::Cx,
        sum: &mut impl crate::Sums,
        dir_ino: u32,
        dir: &mut crate::Inode,
        name: &[u8],
        ino: u32,
        kind: u8,
        reserve: crate::Reserve,
        entry: Option<Id>,
        links: Option<Links>,
    ) -> Result<(), Error> {
        check_name(name)?;
        let need = dirsiz(name.len());
        let mut exists = false;
        let journaled = self.journaled();
        let fits = |s: &Slot| {
            let free = if s.ino == 0 {
                s.reclen
            } else {
                s.reclen - dirsiz(s.namlen)
            };
            free >= need && !(journaled && s.ino == 0 && self.held_slot(cx, s))
        };
        // A name whose removal is held for a rename is made again in its
        // old slot ([`crate::softdep::Deps::held_place`]).
        let held = if journaled && entry.is_some() {
            self.soft(cx, |d| d.held_place(dir_ino, name)).flatten()
        } else {
            None
        };
        let slot = if let Some((lbn, off)) = held {
            if dir
                .dirhash
                .as_ref()
                .is_some_and(|h| h.names.contains_key(name))
            {
                return Err(Error::Exists);
            }
            let offset = lbn * u64::from(self.sb.bsize) + u64::from(off);
            let chunk = offset / crate::len64(DIRBLKSIZ);
            let s = self.scan_chunk(cx, dir, chunk, |s, _| s.offset == offset)?;
            Some(
                s.filter(|s| s.ino == 0 && s.reclen >= need)
                    .ok_or(Error::Corrupt("a held name's slot is gone"))?,
            )
        } else if let Some(h) = &dir.dirhash {
            // Indexed: the name is known not to be there, and the free map
            // names a chunk with room.
            if h.names.contains_key(name) {
                return Err(Error::Exists);
            }
            if journaled {
                // Two a time: as fast as inserts can use what comes free.
                let n = h.held_chunks().min(2);
                self.dirhash_release(cx, dir, n)?;
            }
            let mut tried = None;
            loop {
                let Some(c) = dir.dirhash.as_ref().and_then(|h| h.chunk_with(need)) else {
                    break None;
                };
                if tried.replace(c) == Some(c) {
                    break None;
                }
                if let Some(s) = self.scan_chunk(cx, dir, c, |s, _| fits(s))? {
                    break Some(s);
                }
                // The map counted a slot that is held: put it right, and
                // go on to the next chunk with room.
                self.dirhash_chunk(cx, dir, c)?;
            }
        } else {
            self.scan(cx, dir, |s, n| {
                if s.ino != 0 && n == name {
                    exists = true;
                    return true;
                }
                fits(s)
            })?
        };
        if exists {
            return Err(Error::Exists);
        }
        let sb = &self.sb;
        let fsize = u64::from(sb.fsize);
        let bsize = u64::from(sb.bsize);
        if let Some(s) = slot {
            let at = s.addr * fsize;
            let lbn = s.offset / bsize;
            let indexed = dir.dirhash.is_some();
            let mut room = (0, None);
            let offset = if s.ino == 0 {
                s.offset
            } else {
                s.offset + crate::len64(dirsiz(s.namlen))
            };
            self.journal_ref(cx, JOP_ADDREF, ino, dir_ino, offset, links);
            self.io
                .modify(cx, at, s.bsz, crate::Fill::Read, self.ordered(), &mut |b| {
                    let off = if s.ino == 0 {
                        put_entry(b, s.at, ino, s.reclen, kind, name);
                        s.at
                    } else {
                        let used = dirsiz(s.namlen);
                        b[s.at + 4..s.at + 6].copy_from_slice(&reclen16(used).to_le_bytes());
                        put_entry(b, s.at + used, ino, s.reclen - used, kind, name);
                        s.at + used
                    };
                    if let Some(id) = entry {
                        self.soft(cx, |d| {
                            d.place_entry(
                                id,
                                dir_ino,
                                lbn,
                                at,
                                count32(off),
                                (0, 0),
                                Gone::Link,
                                &Removal::default(),
                            );
                        });
                    }
                    if indexed {
                        room = self.chunk_room(cx, journaled, b, at, s.at);
                    }
                })?;
            if indexed {
                let offset = if s.ino == 0 {
                    s.offset
                } else {
                    s.offset + crate::len64(dirsiz(s.namlen))
                };
                let c = s.offset / crate::len64(DIRBLKSIZ);
                if let Some(h) = dir.dirhash.as_mut() {
                    h.names.insert(name, (ino, offset));
                    h.set_chunk(c, room.0, room.1);
                }
            }
            return Ok(());
        }
        // A new chunk at the end.
        let offset = dir.size;
        let before = dir.blocks;
        let addr = sum.with_sum(|sum| {
            self.balloc(
                cx,
                sum,
                dir_ino,
                dir,
                offset,
                crate::len64(DIRBLKSIZ),
                reserve,
                false,
                true,
            )
        })?;
        dir.size = offset + crate::len64(DIRBLKSIZ);
        self.journal_ref(cx, JOP_ADDREF, ino, dir_ino, offset, links);
        let lbn = offset / bsize;
        let bsz = crate::idx(sb.block_size(dir.size, lbn));
        let within = crate::idx64(offset % bsize);
        let at = addr * fsize;
        // A chunk in space the directory had already is an empty one on
        // the disk if this code or FreeBSD's kernel allocated the space
        // ([`empty_chunks`]). `newfs` leaves zeroes after the first chunk
        // of the directories it makes: then the block is written before
        // the inode can go out with the new size (with the entry rolled
        // back, as ever).
        let fresh = dir.blocks != before;
        let mut valid = fresh;
        if !fresh {
            self.io.read(cx, at, bsz, &mut |b| {
                valid = b[within..within + 4] == [0; 4]
                    && b[within + 4..within + 6] == reclen16(DIRBLKSIZ).to_le_bytes();
            })?;
        }
        if !fresh {
            self.soft(cx, |d| d.dir_grown(dir_ino, offset));
        }
        let mode = if valid {
            self.ordered()
        } else {
            crate::Mode::Sync
        };
        self.io
            .modify(cx, at, bsz, crate::Fill::Read, mode, &mut |b| {
                b[within..within + DIRBLKSIZ].fill(0);
                put_entry(b, within, ino, DIRBLKSIZ, kind, name);
                empty_chunks(b, within + DIRBLKSIZ);
                self.soft(cx, |d| {
                    // The block's new space is its contents.
                    d.contents(addr, at);
                    if let Some(id) = entry {
                        d.place_entry(
                            id,
                            dir_ino,
                            lbn,
                            at,
                            count32(within),
                            (0, 0),
                            Gone::Link,
                            &Removal::default(),
                        );
                    }
                });
            })?;
        if let Some(h) = dir.dirhash.as_mut() {
            h.names.insert(name, (ino, offset));
            h.free.push(reclen16(DIRBLKSIZ - need));
        }
        Ok(())
    }

    /// With a journal and `links` given, records that the entry at
    /// `diroff` of directory `parent` names `ino` (`op` is
    /// [`JOP_ADDREF`]) or no longer does ([`JOP_REMREF`]): before the
    /// entry's block changes.
    pub(crate) fn journal_ref(
        &self,
        cx: &B::Cx,
        op: u32,
        ino: u32,
        parent: u32,
        diroff: u64,
        links: Option<Links>,
    ) {
        let Some(l) = links else {
            return;
        };
        self.journal(cx, |j| {
            j.reference(crate::journal::RefRec {
                op,
                ino,
                parent,
                nlink: l.nlink,
                mode: l.mode,
                diroff,
            });
        });
    }

    /// Removes entry `name` from directory `dir_ino` (FreeBSD's
    /// `ufs_dirremove`): the first entry of a chunk is marked free, any
    /// other joins the one before it. The block is written now; with soft
    /// updates, delayed, the links the entry held (`rmdir`: of a directory
    /// removed from this one) dropping once it is out. Returns the inode
    /// the entry named, and with soft updates what the removal waits for.
    /// `links` is for the journal's record of the removal; `hold` is the
    /// new name of a rename, which the old one waits for on the disk. With
    /// a journal a directory's removal is held the same way behind those
    /// held for renames around it ([`Deps::holds_of`]).
    #[allow(clippy::too_many_arguments)]
    pub fn dir_remove(
        &self,
        cx: &B::Cx,
        dir_ino: u32,
        dir: &mut crate::Inode,
        name: &[u8],
        rmdir: bool,
        links: Option<Links>,
        hold: Option<Id>,
    ) -> Result<(u32, Removal), Error> {
        let s = self.find_entry(cx, dir, name)?.ok_or(Error::NotFound)?;
        self.journal_ref(cx, JOP_REMREF, s.ino, dir_ino, s.offset, links);
        let fsize = u64::from(self.sb.fsize);
        let at = s.addr * fsize;
        let lbn = s.offset / u64::from(self.sb.bsize);
        let mut removal = Removal::default();
        let indexed = dir.dirhash.is_some();
        let journaled = self.journaled();
        // What room the chunk is left with.
        let mut room = (0, None);
        self.io
            .modify(cx, at, s.bsz, crate::Fill::Read, self.ordered(), &mut |b| {
                // A rename's old name stays on the disk until the new one
                // is there: its entry is emptied where it is, and that
                // change held back.
                let kind = b[s.at + 6];
                let gone = if rmdir {
                    Gone::Dir(dir_ino)
                } else {
                    Gone::Link
                };
                let held = journaled
                    .then(|| {
                        self.soft(cx, |d| {
                            let off = count32(s.at);
                            let mut until = d.behind_slot(at, off);
                            if rmdir {
                                until.extend(d.holds_of(s.ino));
                            }
                            until.extend(hold);
                            let what = (s.ino, kind);
                            d.hold_removal(dir_ino, lbn, at, off, what, name, &until, gone)
                        })
                        .flatten()
                    })
                    .flatten();
                if let Some(r) = held {
                    b[s.at..s.at + 4].fill(0);
                    removal = r;
                } else {
                    // A slot with a removal held under what it names stays
                    // a slot of its own.
                    let under = journaled
                        && self
                            .soft(cx, |d| d.held_under(at, count32(s.at)))
                            .unwrap_or(false);
                    match s.prev.filter(|_| !under) {
                        None => b[s.at..s.at + 4].fill(0),
                        Some(p) => {
                            let len =
                                usize::from(u16::from_le_bytes([b[p + 4], b[p + 5]])) + s.reclen;
                            b[p + 4..p + 6].copy_from_slice(&reclen16(len).to_le_bytes());
                        }
                    }
                    self.soft(cx, |d| {
                        removal = d.remove_entry(dir_ino, lbn, at, count32(s.at), s.ino, gone);
                    });
                }
                if indexed {
                    room = self.chunk_room(cx, journaled, b, at, s.at);
                }
            })?;
        if let Some(h) = dir.dirhash.as_mut() {
            let c = s.offset / crate::len64(DIRBLKSIZ);
            h.names.remove(name);
            h.set_chunk(c, room.0, room.1);
        }
        Ok((s.ino, removal))
    }

    /// Points entry `name` of directory `dir_ino` at inode `ino` of type
    /// `kind` (FreeBSD's `ufs_dirrewrite`: a rename over an existing name,
    /// or a moved directory's `..`). The block is written now; with soft
    /// updates, delayed, the change waiting as `entry` says, and what the
    /// entry held (`gone`) dropping once the change is out and `also` is.
    /// Returns the inode it named before.
    #[allow(clippy::too_many_arguments)]
    pub fn dir_rewrite(
        &self,
        cx: &B::Cx,
        dir_ino: u32,
        dir: &mut crate::Inode,
        name: &[u8],
        ino: u32,
        kind: u8,
        entry: Option<Id>,
        gone: Gone,
        also: &Removal,
        links: Option<(Links, Links)>,
    ) -> Result<u32, Error> {
        let s = self.find_entry(cx, dir, name)?.ok_or(Error::NotFound)?;
        if let Some((new, old)) = links {
            self.journal_ref(cx, JOP_ADDREF, ino, dir_ino, s.offset, Some(new));
            self.journal_ref(cx, JOP_REMREF, s.ino, dir_ino, s.offset, Some(old));
        }
        let fsize = u64::from(self.sb.fsize);
        let at = s.addr * fsize;
        let lbn = s.offset / u64::from(self.sb.bsize);
        self.io
            .modify(cx, at, s.bsz, crate::Fill::Read, self.ordered(), &mut |b| {
                let old_type = b[s.at + 6];
                b[s.at..s.at + 4].copy_from_slice(&ino.to_le_bytes());
                b[s.at + 6] = kind;
                if let Some(id) = entry {
                    self.soft(cx, |d| {
                        // A directory replaced is one removed.
                        if matches!(gone, Gone::Dir(_)) {
                            let mut holds = d.behind_slot(at, count32(s.at));
                            holds.extend(d.holds_of(s.ino));
                            d.wait_behind(id, dir_ino, holds);
                        }
                        let old = (s.ino, old_type);
                        d.place_entry(id, dir_ino, lbn, at, count32(s.at), old, gone, also);
                    });
                }
            })?;
        if let Some(h) = dir.dirhash.as_mut() {
            h.names.insert(name, (ino, s.offset));
        }
        Ok(s.ino)
    }

    /// Gives new directory `ino` its first chunk, with `.` and `..`
    /// (`parent`) (FreeBSD's `ufs_mkdir`), returning its address. The
    /// block is written now (delayed with soft updates); the caller writes
    /// the inode.
    pub fn dir_init(
        &self,
        cx: &B::Cx,
        sum: &mut crate::Summary,
        ino: u32,
        ip: &mut crate::Inode,
        parent: u32,
        reserve: crate::Reserve,
    ) -> Result<u64, Error> {
        let addr = self.balloc(
            cx,
            sum,
            ino,
            ip,
            0,
            crate::len64(DIRBLKSIZ),
            reserve,
            false,
            true,
        )?;
        ip.size = crate::len64(DIRBLKSIZ);
        let bsz = crate::idx(self.sb.block_size(ip.size, 0));
        let at = addr * u64::from(self.sb.fsize);
        self.io
            .modify(cx, at, bsz, crate::Fill::Zero, self.ordered(), &mut |b| {
                put_entry(b, 0, ino, dirsiz(1), 4, b".");
                put_entry(b, dirsiz(1), parent, DIRBLKSIZ - dirsiz(1), 4, b"..");
                empty_chunks(b, DIRBLKSIZ);
                self.soft(cx, |d| d.contents(addr, at));
            })?;
        Ok(addr)
    }

    /// Whether directory `dir` holds nothing but `.` and `..` (FreeBSD's
    /// `ufs_dirempty`).
    pub fn dir_empty(&self, cx: &B::Cx, dir: &crate::Inode) -> Result<bool, Error> {
        let other = self.scan(cx, dir, |s, n| s.ino != 0 && n != b"." && n != b"..")?;
        Ok(other.is_none())
    }
}
