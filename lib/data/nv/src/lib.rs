// SPDX-License-Identifier: BSD-2-Clause
//! Packing and unpacking of FreeBSD's "nvlist" binary wire format, the
//! name/value list that `nvlist_pack` and `nvlist_unpack` produce and accept
//! (used, for example, by the `/dev/sndstat` ioctls).
//!
//! The byte layout follows FreeBSD's libnv (BSD-licensed) and was checked
//! byte for byte against output of FreeBSD 15.1's libnv.
//!
//! Wire format summary (all integers in the byte order named by the header):
//!
//! * list header, 19 bytes: magic `0x6c`, version `0`, flags (1 byte),
//!   descriptor count (8 bytes), size (8 bytes).  The size is the number of
//!   bytes that follow this header up to the *end of the whole buffer*, also
//!   for nested lists.
//! * pair header, 19 bytes: type (1), name size including the terminating
//!   zero (2), data size (8), item count (8); then the name; then the data.
//! * a nested list is a pair of type 5 followed by a list header, the nested
//!   pairs and an "up" marker pair (type 255, empty name).  Its data size
//!   covers the nested header and pairs but not the up marker.
//! * an array of lists is a pair of type 11 (data size 0, item count n)
//!   followed by n lists, each a list header, its pairs and a "next" marker
//!   pair (type 254, empty name).
//!
//! Descriptors, binary blobs, null values and scalar arrays are not
//! supported; unpacking them returns [`Error::Unsupported`].

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;

/// Flag: names compare without regard to ASCII case (`NV_FLAG_IGNORE_CASE`).
pub const FLAG_IGNORE_CASE: u8 = 0x01;
/// Flag: names need not be unique (`NV_FLAG_NO_UNIQUE`).
pub const FLAG_NO_UNIQUE: u8 = 0x02;

/// Maximum nesting depth accepted by [`NvList::unpack`].
pub const MAX_DEPTH: usize = 16;
/// Maximum total number of pairs accepted by [`NvList::unpack`].
pub const MAX_PAIRS: usize = 65536;
/// Maximum name size on the wire, including the terminating zero.
pub const NAME_MAX: usize = 2048;

const HEADER_MAGIC: u8 = 0x6c;
const HEADER_VERSION: u8 = 0;
const FLAG_BIG_ENDIAN: u8 = 0x80;
const PUBLIC_FLAGS: u8 = FLAG_IGNORE_CASE | FLAG_NO_UNIQUE;
const ALL_FLAGS: u8 = PUBLIC_FLAGS | FLAG_BIG_ENDIAN;
const LIST_HEADER: usize = 19;
const PAIR_HEADER: usize = 19;

const T_NULL: u8 = 1;
const T_BOOL: u8 = 2;
const T_NUMBER: u8 = 3;
const T_STRING: u8 = 4;
const T_LIST: u8 = 5;
const T_LISTS: u8 = 11;
const T_LAST: u8 = 12;
const T_ARRAY_NEXT: u8 = 254;
const T_UP: u8 = 255;

/// Why [`NvList::unpack`] refused its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The buffer ended inside a header or value.
    Truncated,
    /// A list header has the wrong magic number.
    BadMagic,
    /// A list header has an unknown version.
    BadVersion,
    /// A list header has unknown flag bits.
    BadFlags,
    /// A list header's size does not match the bytes that remain.
    BadSize,
    /// A list header claims file descriptors, which cannot be carried.
    BadDescriptors,
    /// A pair has an unknown type number.
    BadType,
    /// A pair type that this crate does not handle (the type number).
    Unsupported(u8),
    /// A pair name is empty, too long, unterminated or not UTF-8.
    BadName,
    /// A pair's data size, item count or content is invalid.
    BadData,
    /// Lists nest deeper than [`MAX_DEPTH`].
    TooDeep,
    /// More than [`MAX_PAIRS`] pairs.
    TooManyPairs,
    /// A name appears twice in one list that requires unique names.
    Duplicate,
    /// An "up" or "next" marker where it does not belong, or a missing one.
    BadMarker,
}

/// One value of a pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A boolean.
    Bool(bool),
    /// A 64-bit unsigned number.
    Number(u64),
    /// A string (packed with its terminating zero; cut at an embedded zero).
    String(String),
    /// A nested list.
    List(NvList),
    /// An array of nested lists.
    Lists(Vec<NvList>),
}

/// An ordered name/value list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NvList {
    flags: u8,
    pairs: Vec<(String, Value)>,
}

/// Name as it appears on the wire: cut at an embedded zero and at
/// `NAME_MAX - 1` bytes (never inside a character, so it stays valid text).
fn clip(s: &str, max: usize) -> &str {
    let mut end = s.find('\0').unwrap_or(s.len());
    if end > max {
        end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
    }
    &s[..end]
}

fn wire_name(s: &str) -> &str {
    clip(s, NAME_MAX - 1)
}

impl NvList {
    /// An empty list with no flags.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty list with the given public flags ([`FLAG_IGNORE_CASE`],
    /// [`FLAG_NO_UNIQUE`]); other bits are dropped.
    pub fn with_flags(flags: u8) -> Self {
        Self {
            flags: flags & PUBLIC_FLAGS,
            pairs: Vec::new(),
        }
    }

    /// The public flags.
    pub fn flags(&self) -> u8 {
        self.flags
    }

    /// Append a pair.  Duplicate names are not checked here.
    pub fn add(&mut self, name: &str, v: Value) {
        self.pairs.push((String::from(name), v));
    }

    fn names_equal(&self, a: &str, b: &str) -> bool {
        if self.flags & FLAG_IGNORE_CASE != 0 {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    }

    /// The first value stored under `name`.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.pairs
            .iter()
            .find(|(n, _)| self.names_equal(n, name))
            .map(|(_, v)| v)
    }

    /// Whether a pair named `name` exists.
    pub fn exists(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Iterate over the pairs in order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.pairs.iter().map(|(n, v)| (n.as_str(), v))
    }

    /// Number of pairs.
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    /// Whether the list has no pairs.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// The boolean stored under `name`, if that is its type.
    pub fn get_bool(&self, name: &str) -> Option<bool> {
        match self.get(name) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    /// The number stored under `name`, if that is its type.
    pub fn get_number(&self, name: &str) -> Option<u64> {
        match self.get(name) {
            Some(Value::Number(n)) => Some(*n),
            _ => None,
        }
    }

    /// The string stored under `name`, if that is its type.
    pub fn get_string(&self, name: &str) -> Option<&str> {
        match self.get(name) {
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    /// The nested list stored under `name`, if that is its type.
    pub fn get_list(&self, name: &str) -> Option<&NvList> {
        match self.get(name) {
            Some(Value::List(l)) => Some(l),
            _ => None,
        }
    }

    /// The array of lists stored under `name`, if that is its type.
    pub fn get_lists(&self, name: &str) -> Option<&[NvList]> {
        match self.get(name) {
            Some(Value::Lists(l)) => Some(l.as_slice()),
            _ => None,
        }
    }

    // ---- packing ----

    /// Bytes of the pairs of this list (without the list header).
    fn body_size(&self) -> usize {
        self.pairs
            .iter()
            .map(|(n, v)| PAIR_HEADER + wire_name(n).len() + 1 + value_size(v))
            .sum()
    }

    /// Exact length of [`pack`](Self::pack)'s output.
    pub fn packed_size(&self) -> usize {
        LIST_HEADER + self.body_size()
    }

    /// Serialize in the format of libnv's `nvlist_pack`, in host byte order.
    pub fn pack(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.packed_size());
        let mut headers = Vec::new();
        self.pack_into(&mut out, &mut headers);
        // Each list's size field counts to the end of the whole buffer.
        let total = out.len();
        for pos in headers {
            let size = (total - pos - LIST_HEADER) as u64;
            out[pos + 11..pos + 19].copy_from_slice(&size.to_ne_bytes());
        }
        out
    }

    fn pack_header(&self, out: &mut Vec<u8>, headers: &mut Vec<usize>) {
        headers.push(out.len());
        let mut flags = self.flags;
        if cfg!(target_endian = "big") {
            flags |= FLAG_BIG_ENDIAN;
        }
        out.extend_from_slice(&[HEADER_MAGIC, HEADER_VERSION, flags]);
        out.extend_from_slice(&0u64.to_ne_bytes()); // descriptors
        out.extend_from_slice(&0u64.to_ne_bytes()); // size, patched later
    }

    fn pack_pair_header(out: &mut Vec<u8>, ty: u8, name: &str, datasize: u64, nitems: u64) {
        out.push(ty);
        out.extend_from_slice(&(u16::try_from(name.len() + 1).unwrap_or(u16::MAX)).to_ne_bytes());
        out.extend_from_slice(&datasize.to_ne_bytes());
        out.extend_from_slice(&nitems.to_ne_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }

    fn pack_into(&self, out: &mut Vec<u8>, headers: &mut Vec<usize>) {
        self.pack_header(out, headers);
        self.pack_pairs(out, headers);
    }

    fn pack_pairs(&self, out: &mut Vec<u8>, headers: &mut Vec<usize>) {
        for (name, value) in &self.pairs {
            let name = wire_name(name);
            match value {
                Value::Bool(b) => {
                    Self::pack_pair_header(out, T_BOOL, name, 1, 0);
                    out.push(*b as u8);
                }
                Value::Number(n) => {
                    Self::pack_pair_header(out, T_NUMBER, name, 8, 0);
                    out.extend_from_slice(&n.to_ne_bytes());
                }
                Value::String(s) => {
                    let s = clip(s, usize::MAX);
                    Self::pack_pair_header(out, T_STRING, name, s.len() as u64 + 1, 0);
                    out.extend_from_slice(s.as_bytes());
                    out.push(0);
                }
                Value::List(l) => {
                    let datasize = (LIST_HEADER + l.body_size()) as u64;
                    Self::pack_pair_header(out, T_LIST, name, datasize, 0);
                    l.pack_into(out, headers);
                    Self::pack_pair_header(out, T_UP, "", 0, 0);
                }
                Value::Lists(ls) => {
                    Self::pack_pair_header(out, T_LISTS, name, 0, ls.len() as u64);
                    for l in ls {
                        l.pack_into(out, headers);
                        Self::pack_pair_header(out, T_ARRAY_NEXT, "", 0, 0);
                    }
                }
            }
        }
    }

    // ---- unpacking ----

    /// Parse a buffer made by `nvlist_pack` (either byte order).  Never
    /// panics; nesting is limited to [`MAX_DEPTH`] and the total number of
    /// pairs to [`MAX_PAIRS`].  Values may not carry descriptors.
    pub fn unpack(bytes: &[u8]) -> Result<NvList, Error> {
        let mut r = Reader {
            buf: bytes,
            pos: 0,
            pairs: 0,
            big: false,
        };
        r.list(0, End::Buffer)
    }
}

fn value_size(v: &Value) -> usize {
    match v {
        Value::Bool(_) => 1,
        Value::Number(_) => 8,
        Value::String(s) => clip(s, usize::MAX).len() + 1,
        Value::List(l) => LIST_HEADER + l.body_size() + PAIR_HEADER + 1,
        Value::Lists(ls) => ls
            .iter()
            .map(|l| LIST_HEADER + l.body_size() + PAIR_HEADER + 1)
            .sum(),
    }
}

/// What ends the list being read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// The end of the buffer (top level).
    Buffer,
    /// An "up" marker (a nested list).
    Up,
    /// A "next" marker (an element of an array of lists).
    Next,
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    pairs: usize,
    big: bool,
}

struct PairHeader {
    ty: u8,
    datasize: u64,
    nitems: u64,
}

impl<'a> Reader<'a> {
    fn left(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.left() < n {
            return Err(Error::Truncated);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u16(&self, b: &[u8]) -> u16 {
        let a = [b[0], b[1]];
        if self.big {
            u16::from_be_bytes(a)
        } else {
            u16::from_le_bytes(a)
        }
    }

    fn u64_of(big: bool, b: &[u8]) -> u64 {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[..8]);
        if big {
            u64::from_be_bytes(a)
        } else {
            u64::from_le_bytes(a)
        }
    }

    /// Read a list header; returns the list's public flags.  `set_order`
    /// says whether this header's byte order governs the pairs that follow.
    fn header(&mut self, set_order: bool) -> Result<u8, Error> {
        let h = self.take(LIST_HEADER)?;
        if h[0] != HEADER_MAGIC {
            return Err(Error::BadMagic);
        }
        if h[1] != HEADER_VERSION {
            return Err(Error::BadVersion);
        }
        let flags = h[2];
        if flags & !ALL_FLAGS != 0 {
            return Err(Error::BadFlags);
        }
        let big = flags & FLAG_BIG_ENDIAN != 0;
        if Self::u64_of(big, &h[3..11]) != 0 {
            return Err(Error::BadDescriptors);
        }
        let size = Self::u64_of(big, &h[11..19]);
        if size != self.left() as u64 {
            return Err(Error::BadSize);
        }
        if set_order {
            self.big = big;
        }
        Ok(flags & PUBLIC_FLAGS)
    }

    fn pair_header(&mut self) -> Result<(PairHeader, &'a str), Error> {
        let h = self.take(PAIR_HEADER)?;
        let ty = h[0];
        if ty < T_NULL || (ty > T_LAST && ty != T_ARRAY_NEXT && ty != T_UP) {
            return Err(Error::BadType);
        }
        let namesize = self.u16(&h[1..3]) as usize;
        let datasize = Self::u64_of(self.big, &h[3..11]);
        let nitems = Self::u64_of(self.big, &h[11..19]);
        if namesize == 0 || namesize > NAME_MAX {
            return Err(Error::BadName);
        }
        let raw = self.take(namesize).map_err(|_| Error::BadName)?;
        let (last, text) = raw.split_last().ok_or(Error::BadName)?;
        if *last != 0 || text.contains(&0) {
            return Err(Error::BadName);
        }
        let name = core::str::from_utf8(text).map_err(|_| Error::BadName)?;
        if datasize > self.left() as u64 {
            return Err(Error::Truncated);
        }
        Ok((
            PairHeader {
                ty,
                datasize,
                nitems,
            },
            name,
        ))
    }

    fn list(&mut self, depth: usize, end: End) -> Result<NvList, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let flags = self.header(end != End::Up)?;
        let mut list = NvList::with_flags(flags);
        let mut names: BTreeSet<String> = BTreeSet::new();
        loop {
            if self.left() == 0 {
                return if end == End::Buffer {
                    Ok(list)
                } else {
                    Err(Error::BadMarker)
                };
            }
            let (ph, name) = self.pair_header()?;
            match ph.ty {
                T_UP | T_ARRAY_NEXT => {
                    let want = if ph.ty == T_UP { End::Up } else { End::Next };
                    if want != end || !name.is_empty() || ph.datasize != 0 || ph.nitems != 0 {
                        return Err(Error::BadMarker);
                    }
                    return Ok(list);
                }
                _ => {}
            }
            self.pairs += 1;
            if self.pairs > MAX_PAIRS {
                return Err(Error::TooManyPairs);
            }
            if flags & FLAG_NO_UNIQUE == 0 {
                let key = if flags & FLAG_IGNORE_CASE != 0 {
                    name.to_ascii_lowercase()
                } else {
                    String::from(name)
                };
                if !names.insert(key) {
                    return Err(Error::Duplicate);
                }
            }
            let value = self.value(&ph, depth)?;
            list.pairs.push((String::from(name), value));
        }
    }

    fn value(&mut self, ph: &PairHeader, depth: usize) -> Result<Value, Error> {
        match ph.ty {
            T_BOOL => {
                if ph.datasize != 1 {
                    return Err(Error::BadData);
                }
                match self.take(1)?[0] {
                    0 => Ok(Value::Bool(false)),
                    1 => Ok(Value::Bool(true)),
                    _ => Err(Error::BadData),
                }
            }
            T_NUMBER => {
                if ph.datasize != 8 {
                    return Err(Error::BadData);
                }
                let b = self.take(8)?;
                Ok(Value::Number(Self::u64_of(self.big, b)))
            }
            T_STRING => {
                // datasize <= left was checked by pair_header.
                let n = usize::try_from(ph.datasize).map_err(|_| Error::BadData)?;
                if n == 0 {
                    return Err(Error::BadData);
                }
                let raw = self.take(n)?;
                let (last, text) = raw.split_last().ok_or(Error::BadData)?;
                if *last != 0 || text.contains(&0) {
                    return Err(Error::BadData);
                }
                let s = core::str::from_utf8(text).map_err(|_| Error::BadData)?;
                Ok(Value::String(String::from(s)))
            }
            T_LIST => {
                if ph.datasize == 0 {
                    return Err(Error::BadData);
                }
                Ok(Value::List(self.list(depth + 1, End::Up)?))
            }
            T_LISTS => {
                // Each element needs at least a header and a marker.
                let min = (LIST_HEADER + PAIR_HEADER + 1) as u64;
                if ph.nitems == 0 || ph.nitems > self.left() as u64 / min {
                    return Err(Error::BadData);
                }
                let mut v = Vec::new();
                for _ in 0..ph.nitems {
                    v.push(self.list(depth + 1, End::Next)?);
                }
                Ok(Value::Lists(v))
            }
            t => Err(Error::Unsupported(t)),
        }
    }
}
