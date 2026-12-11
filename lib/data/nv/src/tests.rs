// SPDX-License-Identifier: BSD-2-Clause
//! Tests; the byte vectors come from FreeBSD 15.1's libnv (BSD-licensed).

#![allow(clippy::cast_possible_truncation)]
use super::*;
use crate::vectors as v;
use alloc::vec;

fn num(n: u64) -> Value {
    Value::Number(n)
}
fn st(s: &str) -> Value {
    Value::String(String::from(s))
}

fn sample_nested() -> NvList {
    let mut c = NvList::new();
    c.add("x", num(7));
    let mut l = NvList::new();
    l.add("c", Value::List(c));
    l.add("after", st("z"));
    l
}

fn sample_array3() -> NvList {
    let mut a0 = NvList::new();
    a0.add("nameunit", st("pcm0"));
    a0.add("pchan", num(2));
    a0.add("bitperfect", Value::Bool(true));
    let mut a1 = NvList::new();
    a1.add("nameunit", st("pcm1"));
    let mut info = NvList::new();
    info.add("k", num(1));
    a1.add("provider_info", Value::List(info));
    let a2 = NvList::new();
    let mut l = NvList::new();
    l.add("dsps", Value::Lists(vec![a0, a1, a2]));
    l.add("tail", num(9));
    l
}

fn check(list: &NvList, bytes: &[u8]) {
    assert_eq!(list.pack(), bytes);
    assert_eq!(list.packed_size(), bytes.len());
    assert_eq!(&NvList::unpack(bytes).unwrap(), list);
}

#[test]
fn empty() {
    check(&NvList::new(), v::EMPTY);
}

#[test]
fn bools() {
    let mut l = NvList::new();
    l.add("b", Value::Bool(true));
    l.add("f", Value::Bool(false));
    check(&l, v::BOOL);
}

#[test]
fn number_and_string() {
    let mut l = NvList::new();
    l.add("n", num(0x0102_0304_0506_0708));
    check(&l, v::NUMBER);
    let mut l = NvList::new();
    l.add("s", st("hello"));
    check(&l, v::STRING);
}

#[test]
fn nested() {
    check(&sample_nested(), v::NESTED);
    let mut l = NvList::new();
    l.add("empty", Value::List(NvList::new()));
    check(&l, v::NESTED_EMPTY);
}

#[test]
fn array_of_one_empty_list() {
    let mut one = NvList::new();
    one.add("dsps", Value::Lists(vec![NvList::new()]));
    check(&one, v::ARRAY1_EMPTY);
}

#[test]
fn array3_exact() {
    check(&sample_array3(), v::ARRAY3);
}

#[test]
fn flags() {
    let mut l = NvList::with_flags(FLAG_IGNORE_CASE);
    l.add("b", Value::Bool(true));
    check(&l, v::IGNORECASE);
    assert_eq!(l.get_bool("B"), Some(true));
    assert!(NvList::new().pack()[2] == 0);
}

#[test]
fn getters() {
    let l = sample_array3();
    let d = l.get_lists("dsps").unwrap();
    assert_eq!(d.len(), 3);
    assert_eq!(d[0].get_string("nameunit"), Some("pcm0"));
    assert_eq!(d[0].get_number("pchan"), Some(2));
    assert_eq!(d[0].get_bool("bitperfect"), Some(true));
    assert_eq!(
        d[1].get_list("provider_info").unwrap().get_number("k"),
        Some(1)
    );
    assert_eq!(l.get_number("tail"), Some(9));
    assert!(l.exists("tail") && !l.exists("nope"));
    assert_eq!(l.get_bool("tail"), None);
    assert_eq!(l.iter().count(), 2);
}

/// Swap the multi-byte fields of a packed list to big-endian and set the flag.
fn to_big(bytes: &[u8]) -> Vec<u8> {
    // Only for buffers made of bool/number/string pairs at top level.
    let mut out = bytes.to_vec();
    out[2] |= FLAG_BIG_ENDIAN;
    out[3..11].reverse();
    out[11..19].reverse();
    let mut p = LIST_HEADER;
    while p < out.len() {
        let ns = u16::from_le_bytes([out[p + 1], out[p + 2]]) as usize;
        let ds = u64::from_le_bytes(out[p + 3..p + 11].try_into().unwrap()) as usize;
        let ty = out[p];
        out[p + 1..p + 3].reverse();
        out[p + 3..p + 11].reverse();
        out[p + 11..p + 19].reverse();
        p += PAIR_HEADER + ns;
        if ty == T_NUMBER {
            out[p..p + 8].reverse();
        }
        p += ds;
    }
    out
}

#[test]
fn big_endian_input() {
    let mut l = NvList::new();
    l.add("n", num(0x0102_0304_0506_0708));
    l.add("s", st("hi"));
    l.add("b", Value::Bool(true));
    let big = to_big(&l.pack());
    assert_eq!(NvList::unpack(&big).unwrap(), l);
}

#[test]
fn rejects() {
    let good = sample_array3().pack();
    let mut b = good.clone();
    b[0] = 0;
    assert_eq!(NvList::unpack(&b), Err(Error::BadMagic));
    let mut b = good.clone();
    b[1] = 1;
    assert_eq!(NvList::unpack(&b), Err(Error::BadVersion));
    let mut b = good.clone();
    b[2] = 0x40;
    assert_eq!(NvList::unpack(&b), Err(Error::BadFlags));
    let mut b = good.clone();
    b[3] = 1;
    assert_eq!(NvList::unpack(&b), Err(Error::BadDescriptors));
    assert_eq!(NvList::unpack(&good[..good.len() - 1]), Err(Error::BadSize));
    assert_eq!(NvList::unpack(&[]), Err(Error::Truncated));
    // Unsupported type: null pair.
    let mut b = v::BOOL.to_vec();
    b[19] = T_NULL;
    assert_eq!(NvList::unpack(&b), Err(Error::Unsupported(T_NULL)));
    // Duplicate names.
    let mut l = NvList::new();
    l.add("a", num(1));
    l.add("a", num(2));
    assert_eq!(NvList::unpack(&l.pack()), Err(Error::Duplicate));
    let mut l = NvList::with_flags(FLAG_NO_UNIQUE);
    l.add("a", num(1));
    l.add("a", num(2));
    assert_eq!(NvList::unpack(&l.pack()).unwrap(), l);
}

#[test]
fn depth_limit() {
    let mut l = NvList::new();
    for _ in 0..MAX_DEPTH {
        let mut p = NvList::new();
        p.add("c", Value::List(l));
        l = p;
    }
    // Sixteen wrappers around the innermost list: depth 16 is accepted.
    assert!(NvList::unpack(&l.pack()).is_ok());
    let mut p = NvList::new();
    p.add("c", Value::List(l));
    assert_eq!(NvList::unpack(&p.pack()), Err(Error::TooDeep));
}

#[test]
fn pair_limit() {
    let mut l = NvList::with_flags(FLAG_NO_UNIQUE);
    for _ in 0..MAX_PAIRS {
        l.add("a", Value::Bool(true));
    }
    assert!(NvList::unpack(&l.pack()).is_ok());
    l.add("a", Value::Bool(true));
    assert_eq!(NvList::unpack(&l.pack()), Err(Error::TooManyPairs));
}

#[test]
fn hostile_array_count() {
    // An array pair claiming u64::MAX elements.
    let mut b = vec![HEADER_MAGIC, 0, 0];
    b.extend_from_slice(&[0u8; 8]);
    let body_len = PAIR_HEADER + 2;
    b.extend_from_slice(&(body_len as u64).to_le_bytes());
    b.push(T_LISTS);
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&0u64.to_le_bytes());
    b.extend_from_slice(&u64::MAX.to_le_bytes());
    b.extend_from_slice(b"a\0");
    assert_eq!(NvList::unpack(&b), Err(Error::BadData));
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn fuzz_random_truncated_flipped() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let seeds = [
        sample_array3().pack(),
        sample_nested().pack(),
        v::BOOL.to_vec(),
    ];
    for _ in 0..20000 {
        // Random bytes.
        let n = (rng.next() % 200) as usize;
        let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        let _ = NvList::unpack(&junk);
        // Random bytes behind a valid header.
        let mut hdr = vec![HEADER_MAGIC, 0, 0];
        hdr.extend_from_slice(&[0u8; 8]);
        hdr.extend_from_slice(&(n as u64).to_le_bytes());
        hdr.extend_from_slice(&junk);
        let _ = NvList::unpack(&hdr);
        for s in &seeds {
            // Truncated.
            let cut = (rng.next() as usize) % (s.len() + 1);
            let _ = NvList::unpack(&s[..cut]);
            // Bit flips.
            let mut m = s.clone();
            for _ in 0..1 + rng.next() % 4 {
                let i = (rng.next() as usize) % m.len();
                m[i] ^= 1 << (rng.next() % 8);
            }
            let _ = NvList::unpack(&m);
            // Bit flips with the size field repaired so parsing goes deeper.
            let total = (m.len() - LIST_HEADER) as u64;
            m[11..19].copy_from_slice(&total.to_le_bytes());
            if let Ok(l) = NvList::unpack(&m) {
                // Whatever parses must pack back to something that parses.
                assert_eq!(NvList::unpack(&l.pack()).as_ref(), Ok(&l));
            }
        }
    }
}

#[test]
fn sndstat_shape_round_trip() {
    let mut devs = Vec::new();
    for i in 0..5u64 {
        let mut d = NvList::new();
        d.add("nameunit", st(&alloc::format!("pcm{i}")));
        d.add("devnode", st("dsp0"));
        d.add("from_user", Value::Bool(true));
        d.add("pchan", num(i));
        let mut info = NvList::new();
        info.add("min_rate", num(8000));
        info.add("formats", num(0x10));
        d.add("info_play", Value::List(info));
        devs.push(d);
    }
    let mut l = NvList::new();
    l.add("dsps", Value::Lists(devs));
    let b = l.pack();
    assert_eq!(b.len(), l.packed_size());
    assert_eq!(NvList::unpack(&b).unwrap(), l);
}

#[test]
fn clipping() {
    let mut l = NvList::new();
    l.add("a\0b", st("x\0y"));
    let back = NvList::unpack(&l.pack()).unwrap();
    assert_eq!(back.get_string("a"), Some("x"));
    assert_eq!(l.packed_size(), l.pack().len());
}
