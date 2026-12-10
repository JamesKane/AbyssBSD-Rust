// SPDX-License-Identifier: BSD-2-Clause
//! FreeBSD's textdump on a disk: the dump header, the ustar blocks, and the order they are written
//! in (docs/DUMP.md, ADR-0030).
//!
//! A textdump is a few text files in a tar stream, kept at the **end** of a dump partition so
//! that FreeBSD's `savecore(8)` finds it: the last 512-byte sector holds a `kerneldumpheader`;
//! the stream's blocks lie below it in descending address order (the first file's header just
//! under the trailer); the same header, with the stream's length, sits below the stream. The
//! layout is `sys/ddb/db_textdump.c` and `sys/sys/kerneldump.h` of FreeBSD 15.1, which are the
//! behavioral reference; nothing here is copied from them.
//!
//! The crate does no allocation and takes no lock: in a panic the writer is called with the
//! memory a dump needs already set aside (`buf`), and a [`Sink`] that cannot sleep.

#![no_std]
#![forbid(unsafe_code)]
#![allow(
    clippy::cast_possible_truncation,
    reason = "every length cast is of a value a block or a message buffer bounds"
)]

/// The sector size of a textdump (`TEXTDUMP_BLOCKSIZE`): also the header's and a tar block's.
pub const BLOCK: usize = 512;
/// Nothing is written below this offset of the partition (`SIZEOF_METADATA`).
pub const METADATA: u64 = 64 * 1024;
/// `TEXTDUMPMAGIC`.
pub const MAGIC: &[u8] = b"FreeBSD Text Dump";
/// `KERNELDUMPMAGIC_CLEARED`, what `savecore` writes over a header once it has taken a dump.
pub const MAGIC_CLEARED: &[u8] = b"Cleared Kernel Dump";
/// `KERNELDUMPMAGIC`: a memory dump, which this kernel never writes but must not mistake.
pub const MAGIC_KERNEL: &[u8] = b"FreeBSD Kernel Dump";
/// `KERNELDUMPVERSION` and `KERNELDUMP_TEXT_VERSION`.
pub const VERSION: u32 = 4;

/// `(MACHINE_ARCH, KERNELDUMP_*_VERSION)` of each architecture.
pub const ARCH_AARCH64: (&str, u32) = ("aarch64", 1);
/// See [`ARCH_AARCH64`].
pub const ARCH_AMD64: (&str, u32) = ("amd64", 2);
/// See [`ARCH_AARCH64`].
pub const ARCH_RISCV64: (&str, u32) = ("riscv64", 1);

// Offsets in `struct kerneldumpheader`, whose size is one block.
const OFF_MAGIC: usize = 0;
const LEN_MAGIC: usize = 20;
const OFF_ARCH: usize = 20;
const LEN_ARCH: usize = 12;
const OFF_VERSION: usize = 32;
const OFF_ARCH_VERSION: usize = 36;
const OFF_LENGTH: usize = 40;
const OFF_TIME: usize = 48;
const OFF_KEY_SIZE: usize = 56;
const OFF_BLOCK_SIZE: usize = 60;
const OFF_HOSTNAME: usize = 64;
const LEN_HOSTNAME: usize = 64;
const OFF_VERSION_STRING: usize = 128;
const LEN_VERSION_STRING: usize = 192;
const OFF_PANIC: usize = 320;
const LEN_PANIC: usize = 175;
const OFF_COMPRESSION: usize = 495;
const OFF_EXTENT: usize = 496;
const OFF_PARITY: usize = 508;

/// What a dump header says (`dump_init_header`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header<'a> {
    /// `MACHINE_ARCH` and the architecture's dump version: [`ARCH_AMD64`] and the others.
    pub architecture: (&'a str, u32),
    /// The stream's length in bytes, headers excluded.
    pub length: u64,
    /// Seconds since the epoch.
    pub time: u64,
    /// The host name.
    pub hostname: &'a str,
    /// The kernel's version string.
    pub version: &'a str,
    /// The panic message, empty if none.
    pub panic: &'a str,
}

/// Copies `s` into `dst` as `strlcpy` does: truncated to leave a NUL, which the zeroed rest gives.
fn put_str(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
}

/// `kerneldump_parity`: the XOR of the header's 32-bit words in the CPU's order (little-endian on
/// both architectures), the parity word as stored. The other numbers are big-endian on disk
/// (`htod32`).
#[must_use]
pub fn parity(block: &[u8; BLOCK]) -> u32 {
    block
        .as_chunks::<4>()
        .0
        .iter()
        .fold(0, |p, w| p ^ u32::from_le_bytes(*w))
}

/// The header block for `h`, parity included.
#[must_use]
pub fn encode_header(h: &Header<'_>) -> [u8; BLOCK] {
    let mut b = [0u8; BLOCK];
    put_str(
        &mut b[OFF_MAGIC..OFF_MAGIC + LEN_MAGIC],
        "FreeBSD Text Dump",
    );
    put_str(&mut b[OFF_ARCH..OFF_ARCH + LEN_ARCH], h.architecture.0);
    b[OFF_VERSION..OFF_VERSION + 4].copy_from_slice(&VERSION.to_be_bytes());
    b[OFF_ARCH_VERSION..OFF_ARCH_VERSION + 4].copy_from_slice(&h.architecture.1.to_be_bytes());
    b[OFF_LENGTH..OFF_LENGTH + 8].copy_from_slice(&h.length.to_be_bytes());
    b[OFF_TIME..OFF_TIME + 8].copy_from_slice(&h.time.to_be_bytes());
    b[OFF_KEY_SIZE..OFF_KEY_SIZE + 4].copy_from_slice(&0u32.to_be_bytes());
    b[OFF_BLOCK_SIZE..OFF_BLOCK_SIZE + 4].copy_from_slice(&(BLOCK as u32).to_be_bytes());
    put_str(
        &mut b[OFF_HOSTNAME..OFF_HOSTNAME + LEN_HOSTNAME],
        h.hostname,
    );
    let v = &mut b[OFF_VERSION_STRING..OFF_VERSION_STRING + LEN_VERSION_STRING];
    put_str(v, h.version);
    if h.version.len() >= LEN_VERSION_STRING {
        // A version string that did not fit ends in a newline (`dump_init_header`).
        v[LEN_VERSION_STRING - 2] = b'\n';
    }
    put_str(&mut b[OFF_PANIC..OFF_PANIC + LEN_PANIC], h.panic);
    b[OFF_COMPRESSION] = 0;
    b[OFF_EXTENT..OFF_EXTENT + 8].copy_from_slice(&h.length.to_be_bytes());
    let p = parity(&b);
    b[OFF_PARITY..OFF_PARITY + 4].copy_from_slice(&p.to_le_bytes());
    b
}

/// What kind of dump a header block starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A textdump, the only kind this kernel writes.
    Text,
    /// A memory dump.
    Kernel,
    /// A dump `savecore` has taken.
    Cleared,
}

/// Why a block is not a dump header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderError {
    /// Not one block.
    Size,
    /// No dump magic.
    Magic,
    /// The parity word does not match.
    Parity,
}

/// A header read back: its numbers, and its strings up to their NULs.
#[derive(Clone, Copy, Debug)]
pub struct Parsed<'a> {
    raw: &'a [u8; BLOCK],
    /// Which kind of dump.
    pub kind: Kind,
    /// The header's version.
    pub version: u32,
    /// The stream's length in bytes.
    pub length: u64,
    /// When it was written.
    pub time: u64,
    /// The sector size it was written for.
    pub block_size: u32,
}

fn cstr(b: &[u8]) -> &str {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(&b[..n]).unwrap_or("")
}

impl Parsed<'_> {
    /// The host name.
    #[must_use]
    pub fn hostname(&self) -> &str {
        cstr(&self.raw[OFF_HOSTNAME..OFF_HOSTNAME + LEN_HOSTNAME])
    }
    /// The kernel's version string.
    #[must_use]
    pub fn version_string(&self) -> &str {
        cstr(&self.raw[OFF_VERSION_STRING..OFF_VERSION_STRING + LEN_VERSION_STRING])
    }
    /// The panic message.
    #[must_use]
    pub fn panic_string(&self) -> &str {
        cstr(&self.raw[OFF_PANIC..OFF_PANIC + LEN_PANIC])
    }
    /// The architecture name.
    #[must_use]
    pub fn architecture(&self) -> &str {
        cstr(&self.raw[OFF_ARCH..OFF_ARCH + LEN_ARCH])
    }
}

/// Reads a header block, as `savecore` does: the magic, then the parity.
///
/// # Errors
///
/// [`HeaderError`] says which check failed.
pub fn parse_header(b: &[u8]) -> Result<Parsed<'_>, HeaderError> {
    let raw: &[u8; BLOCK] = b.try_into().map_err(|_| HeaderError::Size)?;
    let magic = cstr(&raw[OFF_MAGIC..OFF_MAGIC + LEN_MAGIC]).as_bytes();
    let kind = if magic == MAGIC {
        Kind::Text
    } else if magic == MAGIC_KERNEL {
        Kind::Kernel
    } else if magic == MAGIC_CLEARED {
        Kind::Cleared
    } else {
        return Err(HeaderError::Magic);
    };
    let mut z = *raw;
    z[OFF_PARITY..OFF_PARITY + 4].fill(0);
    let stored = u32::from_le_bytes([
        raw[OFF_PARITY],
        raw[OFF_PARITY + 1],
        raw[OFF_PARITY + 2],
        raw[OFF_PARITY + 3],
    ]);
    // The parity word makes the whole block XOR to zero.
    if parity(&z) != stored {
        return Err(HeaderError::Parity);
    }
    let u32_at = |o: usize| u32::from_be_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
    let u64_at = |o: usize| {
        let mut x = [0u8; 8];
        x.copy_from_slice(&raw[o..o + 8]);
        u64::from_be_bytes(x)
    };
    Ok(Parsed {
        raw,
        kind,
        version: u32_at(OFF_VERSION),
        length: u64_at(OFF_LENGTH),
        time: u64_at(OFF_TIME),
        block_size: u32_at(OFF_BLOCK_SIZE),
    })
}

// A ustar header's fields (`struct ustar_header`).
const UH_MODE: usize = 100;
const UH_UID: usize = 108;
const UH_GID: usize = 116;
const UH_SIZE: usize = 124;
const UH_MTIME: usize = 136;
const UH_SUM: usize = 148;
const UH_MAGIC: usize = 257;
const UH_OWNER: usize = 265;
const UH_GROUP: usize = 297;

/// Writes `v` in octal, `strlcpy`-style, into `dst` (a NUL ends it): `%o`.
fn put_octal(dst: &mut [u8], mut v: u64) {
    let mut digits = [0u8; 22];
    let mut n = 0;
    loop {
        digits[n] = b'0' + (v & 7) as u8;
        n += 1;
        v >>= 3;
        if v == 0 {
            break;
        }
    }
    let n = n.min(dst.len() - 1);
    for i in 0..n {
        dst[i] = digits[n - 1 - i];
    }
}

/// The ustar header of a file `name` of `size` bytes modified at `mtime` (`textdump_mkustar`).
#[must_use]
pub fn encode_ustar(name: &str, size: u32, mtime: u64) -> [u8; BLOCK] {
    let mut b = [0u8; BLOCK];
    put_str(&mut b[..100], name);
    put_str(&mut b[UH_MODE..UH_MODE + 8], "0600");
    put_str(&mut b[UH_UID..UH_UID + 8], "0");
    put_str(&mut b[UH_GID..UH_GID + 8], "0");
    put_octal(&mut b[UH_SIZE..UH_SIZE + 12], u64::from(size));
    put_octal(&mut b[UH_MTIME..UH_MTIME + 12], mtime);
    put_str(&mut b[UH_MAGIC..UH_MAGIC + 6], "ustar");
    put_str(&mut b[UH_OWNER..UH_OWNER + 32], "root");
    put_str(&mut b[UH_GROUP..UH_GROUP + 32], "wheel");
    // The checksum is taken with its own field as spaces, then written as "%6o" and a NUL, the
    // eighth byte staying a space.
    b[UH_SUM..UH_SUM + 8].fill(b' ');
    let sum: u32 = b.iter().map(|&c| u32::from(c)).sum();
    let mut oct = [0u8; 7];
    put_octal(&mut oct, u64::from(sum));
    let digits = oct.iter().position(|&c| c == 0).unwrap_or(7);
    b[UH_SUM..UH_SUM + 6].fill(b' ');
    b[UH_SUM + 6 - digits..UH_SUM + 6].copy_from_slice(&oct[..digits]);
    b[UH_SUM + 6] = 0;
    b
}

/// A file's name and size out of a ustar header block (the reader's side), `None` if it is not
/// one (no `ustar` magic, or a checksum that does not match).
#[must_use]
pub fn parse_ustar(b: &[u8; BLOCK]) -> Option<(&str, u32)> {
    if cstr(&b[UH_MAGIC..UH_MAGIC + 6]) != "ustar" {
        return None;
    }
    let mut z = *b;
    z[UH_SUM..UH_SUM + 8].fill(b' ');
    let sum: u32 = z.iter().map(|&c| u32::from(c)).sum();
    let stored = cstr(&b[UH_SUM..UH_SUM + 7]).trim();
    if u32::from_str_radix(stored, 8).ok()? != sum {
        return None;
    }
    let size = u32::from_str_radix(cstr(&b[UH_SIZE..UH_SIZE + 12]), 8).ok()?;
    Some((cstr(&b[..100]), size))
}

/// Why a dump was not written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The partition cannot hold the metadata gap, two headers and one block of data.
    TooSmall,
    /// A write would lie outside the partition, in the metadata gap, or off a sector.
    Bounds,
    /// The scratch buffer is shorter than two blocks or not a whole number of them.
    Scratch,
    /// The stream ran into the metadata gap: the partition is too small for the messages.
    NoSpace,
    /// The disk did not take a write or a flush.
    Sink,
}

/// What a [`Sink`] could not do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinkError;

/// Where a dump goes: a disk's dump path (`sys/storage`'s `DumpTarget`), offsets relative to the
/// partition. It takes no `&Sleepable`, so it cannot sleep.
pub trait Sink {
    /// Writes whole sectors at byte `offset`.
    ///
    /// # Errors
    ///
    /// [`SinkError`] if the disk did not take them.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), SinkError>;
    /// Makes what was written durable.
    ///
    /// # Errors
    ///
    /// [`SinkError`] if the disk did not.
    fn flush(&mut self) -> Result<(), SinkError>;
}

/// The messages, as a ring copies them out piece by piece without a lock.
pub trait Source {
    /// Fills a prefix of `out` with the next bytes and returns how many, 0 at the end.
    fn read(&mut self, out: &mut [u8]) -> usize;
}

/// `dump_check_bounds`: the one place a partition offset is checked before it becomes a disk
/// address. Whole sectors, past the metadata gap, inside the partition.
///
/// # Errors
///
/// [`Error::Bounds`] for anything else.
pub fn check_bounds(media_size: u64, offset: u64, len: usize) -> Result<(), Error> {
    let len = len as u64;
    if len == 0
        || !offset.is_multiple_of(BLOCK as u64)
        || !len.is_multiple_of(BLOCK as u64)
        || offset < METADATA
        || offset.checked_add(len).is_none_or(|end| end > media_size)
    {
        return Err(Error::Bounds);
    }
    Ok(())
}

/// What was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    /// The stream's length in bytes (the headers' `length`).
    pub length: u64,
    /// The message bytes kept (the NULs of an unfilled ring left out).
    pub message_bytes: u32,
}

/// What a dump holds.
#[allow(
    missing_debug_implementations,
    reason = "it holds a borrowed trait object"
)]
pub struct Dump<'a> {
    /// The partition's size in bytes (any remainder under a sector is not used).
    pub media_size: u64,
    /// The header's strings and time; its `length` is filled in by the writer.
    pub header: Header<'a>,
    /// The kernel's messages.
    pub messages: &'a mut dyn Source,
}

/// The stream's blocks, gathered in the scratch buffer from its end backwards so that a run of
/// descending blocks goes out as one write of ascending addresses.
struct Stream<'a, S: Sink> {
    sink: &'a mut S,
    buf: &'a mut [u8],
    media_size: u64,
    /// Blocks held, the newest lowest in the buffer.
    held: usize,
    /// The offset the next block goes to.
    next: u64,
}

impl<S: Sink> Stream<'_, S> {
    fn capacity(&self) -> usize {
        self.buf.len() / BLOCK
    }

    fn send(&mut self) -> Result<(), Error> {
        if self.held == 0 {
            return Ok(());
        }
        let first = self.buf.len() - self.held * BLOCK;
        // The newest block is the lowest; the oldest sits `held - 1` blocks above it.
        let offset = self.next + BLOCK as u64;
        let data = &self.buf[first..];
        check_bounds(self.media_size, offset, data.len())?;
        self.sink.write(offset, data).map_err(|_| Error::Sink)?;
        self.held = 0;
        Ok(())
    }

    /// Puts a block at `next` and moves `next` down.
    fn push(&mut self, block: &[u8; BLOCK]) -> Result<(), Error> {
        if self.held == self.capacity() {
            self.send()?;
        }
        if self.next < METADATA + BLOCK as u64 {
            return Err(Error::NoSpace);
        }
        let at = self.buf.len() - (self.held + 1) * BLOCK;
        self.buf[at..at + BLOCK].copy_from_slice(block);
        self.held += 1;
        self.next -= BLOCK as u64;
        Ok(())
    }
}

/// Writes the textdump of `d` through `sink`, using `buf` (a whole number of blocks, at least
/// two) as the only memory it needs.
///
/// The order is the one DUMP.md §4 gives, so that a dump cut short is no dump: the last sector is
/// zeroed and flushed, so that an older dump cannot be read half overwritten; then the stream and
/// the first header are written and flushed; the last header, which makes it a dump, comes last
/// and is flushed.
///
/// # Errors
///
/// [`Error`]; the last header was not written, so what is on the disk is not a dump.
pub fn write_dump<S: Sink>(sink: &mut S, buf: &mut [u8], d: Dump<'_>) -> Result<Summary, Error> {
    let media = d.media_size & !(BLOCK as u64 - 1);
    if media < METADATA + 2 * BLOCK as u64 {
        return Err(Error::TooSmall);
    }
    if buf.len() < 2 * BLOCK || !buf.len().is_multiple_of(BLOCK) {
        return Err(Error::Scratch);
    }
    let trailer = media - BLOCK as u64;
    let mtime = d.header.time;
    // 1. An older dump is made unreadable first.
    check_bounds(media, trailer, BLOCK)?;
    sink.write(trailer, &[0u8; BLOCK])
        .map_err(|_| Error::Sink)?;
    sink.flush().map_err(|_| Error::Sink)?;
    // 2. The stream, from the block under the trailer down.
    let mut s = Stream {
        sink,
        buf,
        media_size: media,
        held: 0,
        next: trailer - BLOCK as u64,
    };
    // msgbuf.txt: a header with no size, the data, and then the header again with it.
    let header_at = s.next;
    s.push(&encode_ustar("msgbuf.txt", 0, mtime))?;
    let mut total: u32 = 0;
    let mut block = [0u8; BLOCK];
    let mut filled = 0;
    let mut chunk = [0u8; 64];
    loop {
        let n = d.messages.read(&mut chunk).min(chunk.len());
        if n == 0 {
            break;
        }
        for &c in &chunk[..n] {
            // The NULs of a ring that has not filled once are not text.
            if c == 0 {
                continue;
            }
            block[filled] = c;
            filled += 1;
            if filled == BLOCK {
                s.push(&block)?;
                total = total.saturating_add(BLOCK as u32);
                filled = 0;
            }
        }
    }
    total = total.saturating_add(filled as u32);
    if filled != 0 {
        block[filled..].fill(0);
        s.push(&block)?;
    }
    // panic.txt only after a panic: a dump of a clean boot has none.
    let p = d.header.panic;
    if !p.is_empty() {
        let n = p.len().min(BLOCK);
        s.push(&encode_ustar("panic.txt", n as u32, mtime))?;
        let mut b = [0u8; BLOCK];
        b[..n].copy_from_slice(&p.as_bytes()[..n]);
        s.push(&b)?;
    }
    let n = d.header.version.len().min(BLOCK);
    s.push(&encode_ustar("version.txt", n as u32, mtime))?;
    let mut b = [0u8; BLOCK];
    b[..n].copy_from_slice(&d.header.version.as_bytes()[..n]);
    s.push(&b)?;
    s.send()?;
    // The size of msgbuf.txt is known now: its header is written again.
    check_bounds(media, header_at, BLOCK)?;
    s.sink
        .write(header_at, &encode_ustar("msgbuf.txt", total, mtime))
        .map_err(|_| Error::Sink)?;
    // The first header, below the stream, with the stream's length.
    let first = s.next;
    let length = trailer - (first + BLOCK as u64);
    let head = encode_header(&Header { length, ..d.header });
    check_bounds(media, first, BLOCK)?;
    s.sink.write(first, &head).map_err(|_| Error::Sink)?;
    s.sink.flush().map_err(|_| Error::Sink)?;
    // 3. The last header makes it a dump.
    check_bounds(media, trailer, BLOCK)?;
    s.sink.write(trailer, &head).map_err(|_| Error::Sink)?;
    s.sink.flush().map_err(|_| Error::Sink)?;
    Ok(Summary {
        length,
        message_bytes: total,
    })
}

#[cfg(test)]
mod tests;
