// SPDX-License-Identifier: BSD-2-Clause
#![allow(
    clippy::cast_possible_truncation,
    reason = "small images, 64-bit hosts"
)]
extern crate std;
use std::vec;
use std::vec::Vec;

use super::*;

const MEDIA: u64 = METADATA + 64 * 1024;

fn header<'a>(panic: &'a str) -> Header<'a> {
    Header {
        architecture: ARCH_AARCH64,
        length: 0,
        time: 1_765_000_000,
        hostname: "abyss.example",
        version: "AbyssBSD 0.0.0 (arm64, 15.1-RELEASE ABI)",
        panic,
    }
}

/// A partition in memory that records every operation.
struct Disk {
    image: Vec<u8>,
    ops: Vec<Op>,
    fail_after: Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
enum Op {
    Write(u64, usize),
    Flush,
}

impl Disk {
    fn new(size: u64) -> Self {
        Self {
            image: vec![0xAA; size as usize],
            ops: Vec::new(),
            fail_after: None,
        }
    }
    fn check(&mut self) -> Result<(), SinkError> {
        if self.fail_after.is_some_and(|n| self.ops.len() >= n) {
            return Err(SinkError);
        }
        Ok(())
    }
}

impl Sink for Disk {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), SinkError> {
        self.check()?;
        self.ops.push(Op::Write(offset, data.len()));
        let o = offset as usize;
        self.image[o..o + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SinkError> {
        self.check()?;
        self.ops.push(Op::Flush);
        Ok(())
    }
}

struct Text<'a>(&'a [u8]);

impl Source for Text<'_> {
    fn read(&mut self, out: &mut [u8]) -> usize {
        let n = self.0.len().min(out.len()).min(7); // small pieces, as a ring gives
        out[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        n
    }
}

/// `savecore`'s side: the files of the dump that ends `image`, in the order they were written.
fn files(image: &[u8]) -> Vec<(std::string::String, Vec<u8>)> {
    let end = image.len();
    let trailer = parse_header(&image[end - BLOCK..]).expect("trailer");
    assert_eq!(trailer.kind, Kind::Text);
    let first = end - BLOCK - trailer.length as usize - BLOCK;
    let head = parse_header(&image[first..first + BLOCK]).expect("first header");
    assert_eq!(head.length, trailer.length);
    let mut out = Vec::new();
    let mut at = end - 2 * BLOCK;
    while at > first {
        let blk: &[u8; BLOCK] = image[at..at + BLOCK].try_into().unwrap();
        let (name, size) = parse_ustar(blk).expect("ustar header");
        let mut data = Vec::new();
        let mut left = size as usize;
        while left > 0 {
            at -= BLOCK;
            let n = left.min(BLOCK);
            data.extend_from_slice(&image[at..at + n]);
            left -= n;
        }
        out.push((name.into(), data));
        at -= BLOCK;
    }
    assert_eq!(at, first, "the stream ends at the first header");
    out
}

fn dump(msg: &[u8], panic: &str, scratch: usize) -> (Disk, Summary) {
    let mut disk = Disk::new(MEDIA);
    let mut buf = vec![0u8; scratch];
    let mut text = Text(msg);
    let s = write_dump(
        &mut disk,
        &mut buf,
        Dump {
            media_size: MEDIA,
            header: header(panic),
            messages: &mut text,
        },
    )
    .unwrap();
    (disk, s)
}

#[test]
fn a_header_is_one_block_with_fields_where_freebsd_has_them() {
    let b = encode_header(&Header {
        length: 0x1234,
        ..header("panic: x")
    });
    assert_eq!(b.len(), 512);
    assert_eq!(&b[..17], b"FreeBSD Text Dump");
    assert_eq!(b[17], 0);
    assert_eq!(&b[20..27], b"aarch64");
    assert_eq!(u32::from_be_bytes(b[32..36].try_into().unwrap()), 4);
    assert_eq!(u32::from_be_bytes(b[36..40].try_into().unwrap()), 1);
    assert_eq!(u64::from_be_bytes(b[40..48].try_into().unwrap()), 0x1234);
    assert_eq!(
        u64::from_be_bytes(b[48..56].try_into().unwrap()),
        1_765_000_000
    );
    assert_eq!(u32::from_be_bytes(b[60..64].try_into().unwrap()), 512);
    assert_eq!(&b[64..77], b"abyss.example");
    assert_eq!(&b[128..133], b"Abyss");
    assert_eq!(&b[320..328], b"panic: x");
    // The extent is the length; nothing is compressed or encrypted.
    assert_eq!(u64::from_be_bytes(b[496..504].try_into().unwrap()), 0x1234);
    assert_eq!(b[495], 0);
    assert_eq!(u32::from_be_bytes(b[56..60].try_into().unwrap()), 0);
}

#[test]
fn the_parity_word_makes_the_block_xor_to_zero() {
    let b = encode_header(&header("p"));
    assert_eq!(parity(&b), 0);
    let p = parse_header(&b).unwrap();
    assert_eq!(p.kind, Kind::Text);
    assert_eq!(p.hostname(), "abyss.example");
    assert_eq!(p.panic_string(), "p");
    assert_eq!(p.architecture(), "aarch64");
    let mut bad = b;
    bad[100] ^= 1;
    assert_eq!(parse_header(&bad).unwrap_err(), HeaderError::Parity);
    let mut nomagic = b;
    nomagic[0] = b'X';
    assert_eq!(parse_header(&nomagic).unwrap_err(), HeaderError::Magic);
    assert_eq!(parse_header(&b[..100]).unwrap_err(), HeaderError::Size);
}

#[test]
fn strings_are_cut_to_leave_a_nul_and_a_long_version_ends_in_a_newline() {
    let long = "v".repeat(300);
    let host = "h".repeat(100);
    let panic = "p".repeat(300);
    let b = encode_header(&Header {
        hostname: &host,
        version: &long,
        panic: &panic,
        ..header("")
    });
    assert_eq!(b[64 + 63], 0);
    assert_eq!(b[64 + 62], b'h');
    assert_eq!(b[128 + 190], b'\n');
    assert_eq!(b[128 + 191], 0);
    assert_eq!(b[320 + 174], 0);
    assert_eq!(b[320 + 173], b'p');
    let p = parse_header(&b).unwrap();
    assert_eq!(p.hostname().len(), 63);
    assert_eq!(p.panic_string().len(), 174);
}

#[test]
fn a_ustar_header_checks_out_and_carries_its_name_and_size() {
    let b = encode_ustar("msgbuf.txt", 1234, 0o1234);
    assert_eq!(&b[..10], b"msgbuf.txt");
    assert_eq!(&b[100..105], b"0600\0");
    assert_eq!(&b[124..129], b"2322\0"); // 1234 in octal
    assert_eq!(&b[257..263], b"ustar\0");
    assert_eq!(&b[265..269], b"root");
    assert_eq!(&b[297..302], b"wheel");
    assert_eq!(b[156], 0);
    assert_eq!(parse_ustar(&b), Some(("msgbuf.txt", 1234)));
    // The checksum is "%6o", a NUL, and a space.
    assert_eq!(b[154], 0);
    assert_eq!(b[155], b' ');
    let mut bad = b;
    bad[0] = b'x';
    assert_eq!(parse_ustar(&bad), None);
    assert_eq!(parse_ustar(&[0u8; BLOCK]), None);
    // Size 0 is "0".
    assert_eq!(parse_ustar(&encode_ustar("a", 0, 0)), Some(("a", 0)));
}

#[test]
fn a_dump_reads_back_as_its_files_in_the_order_freebsd_writes_them() {
    let msg = b"line one\nline two\npanic: boom\n";
    let (disk, s) = dump(msg, "boom", 4096);
    let f = files(&disk.image);
    let names: Vec<&str> = f.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["msgbuf.txt", "panic.txt", "version.txt"]);
    assert_eq!(f[0].1, msg);
    assert_eq!(f[1].1, b"boom");
    assert_eq!(f[2].1, b"AbyssBSD 0.0.0 (arm64, 15.1-RELEASE ABI)");
    assert_eq!(s.message_bytes as usize, msg.len());
    // msgbuf: header + 1 block; panic: header + 1; version: header + 1.
    assert_eq!(s.length, 6 * 512);
}

#[test]
fn a_clean_boot_has_no_panic_file() {
    let (disk, _) = dump(b"hello\n", "", 1024);
    let names: Vec<_> = files(&disk.image).into_iter().map(|f| f.0).collect();
    assert_eq!(names, ["msgbuf.txt", "version.txt"]);
}

#[test]
fn nuls_in_an_unfilled_ring_are_left_out_and_long_messages_span_blocks() {
    let mut msg = Vec::new();
    for i in 0..400u32 {
        msg.extend_from_slice(std::format!("message number {i}\0\0").as_bytes());
    }
    let text: Vec<u8> = msg.iter().copied().filter(|&c| c != 0).collect();
    assert!(text.len() > 3 * BLOCK);
    let (disk, s) = dump(&msg, "x", 2048);
    assert_eq!(s.message_bytes as usize, text.len());
    assert_eq!(files(&disk.image)[0].1, text);
}

#[test]
fn the_scratch_buffer_size_does_not_change_what_is_written() {
    let msg: Vec<u8> = (0..5000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let (a, _) = dump(&msg, "boom", 1024);
    let (b, _) = dump(&msg, "boom", 64 * 1024);
    assert_eq!(a.image, b.image);
    // A bigger scratch buffer means fewer writes.
    let writes = |d: &Disk| d.ops.iter().filter(|o| matches!(o, Op::Write(..))).count();
    assert!(writes(&b) < writes(&a));
}

#[test]
fn the_order_of_writes_is_zero_stream_first_header_then_last_header() {
    let (disk, s) = dump(b"hi\n", "boom", 4096);
    let trailer = MEDIA - 512;
    let first = trailer - 512 - s.length;
    let ops = &disk.ops;
    // 1. the last sector zeroed and flushed
    assert_eq!(ops[0], Op::Write(trailer, 512));
    assert_eq!(ops[1], Op::Flush);
    // 3. the last header, then a flush, are the final two operations
    assert_eq!(ops[ops.len() - 2], Op::Write(trailer, 512));
    assert_eq!(ops[ops.len() - 1], Op::Flush);
    // 2. the first header is written after the whole stream and before the last header
    let first_at = ops
        .iter()
        .position(|o| *o == Op::Write(first, 512))
        .unwrap();
    assert!(first_at > 1 && first_at < ops.len() - 2);
    assert_eq!(ops[first_at + 1], Op::Flush);
    // Every stream write sits between the two.
    for o in &ops[2..first_at] {
        let Op::Write(off, len) = o else {
            panic!("{o:?}")
        };
        assert!(*off > first && off + *len as u64 <= trailer, "{o:?}");
    }
}

#[test]
fn a_dump_cut_short_leaves_no_valid_trailer() {
    // Fail at every operation in turn: the disk never ends with a header whose stream is missing.
    let (done, _) = dump(b"some messages\n", "boom", 1024);
    let total = done.ops.len();
    // The last operation is the flush after the last header: failing it leaves the header
    // written but not known to be durable, which the error says; every earlier cut leaves none.
    for n in 1..total {
        let mut disk = Disk::new(MEDIA);
        disk.fail_after = Some(n);
        let mut buf = vec![0u8; 1024];
        let mut text = Text(b"some messages\n");
        let r = write_dump(
            &mut disk,
            &mut buf,
            Dump {
                media_size: MEDIA,
                header: header("boom"),
                messages: &mut text,
            },
        );
        assert_eq!(r, Err(Error::Sink), "fail at {n}");
        if n < total - 1 {
            assert!(
                parse_header(&disk.image[MEDIA as usize - 512..]).is_err(),
                "a dump cut at operation {n} reads as a dump"
            );
        }
    }
}

#[test]
fn nothing_is_written_below_the_metadata_gap_or_off_a_sector() {
    let (disk, _) = dump(&[b'x'; 20000], "boom", 4096);
    for o in &disk.ops {
        if let Op::Write(off, len) = o {
            assert!(*off >= METADATA);
            assert_eq!(off % 512, 0);
            assert_eq!(len % 512, 0);
            assert!(off + *len as u64 <= MEDIA);
        }
    }
    assert!(disk.image[..METADATA as usize].iter().all(|&b| b == 0xAA));
}

#[test]
fn bounds_at_every_edge() {
    let m = 1 << 20;
    assert_eq!(check_bounds(m, METADATA, 512), Ok(()));
    assert_eq!(check_bounds(m, m - 512, 512), Ok(()));
    assert_eq!(check_bounds(m, METADATA - 512, 512), Err(Error::Bounds));
    assert_eq!(check_bounds(m, 0, 512), Err(Error::Bounds));
    assert_eq!(check_bounds(m, m, 512), Err(Error::Bounds));
    assert_eq!(check_bounds(m, m - 512, 1024), Err(Error::Bounds));
    assert_eq!(check_bounds(m, METADATA + 1, 512), Err(Error::Bounds));
    assert_eq!(check_bounds(m, METADATA, 100), Err(Error::Bounds));
    assert_eq!(check_bounds(m, METADATA, 0), Err(Error::Bounds));
    assert_eq!(check_bounds(m, u64::MAX - 100, 512), Err(Error::Bounds));
}

#[test]
fn a_partition_too_small_or_a_bad_scratch_buffer_is_refused_before_any_write() {
    let mut disk = Disk::new(MEDIA);
    let mut text = Text(b"x");
    let small = write_dump(
        &mut disk,
        &mut vec![0u8; 1024],
        Dump {
            media_size: METADATA + 1000,
            header: header(""),
            messages: &mut text,
        },
    );
    assert_eq!(small, Err(Error::TooSmall));
    for len in [0, 512, 1500] {
        let r = write_dump(
            &mut disk,
            &mut vec![0u8; len],
            Dump {
                media_size: MEDIA,
                header: header(""),
                messages: &mut text,
            },
        );
        assert_eq!(r, Err(Error::Scratch), "{len}");
    }
    assert!(disk.ops.is_empty());
}

#[test]
fn messages_longer_than_the_partition_run_out_of_space_without_a_dump() {
    // 64 KiB of gap plus room for a few blocks only.
    let media = METADATA + 8 * 512;
    let mut disk = Disk::new(media);
    let mut text = Text(&[b'y'; 10_000]);
    let r = write_dump(
        &mut disk,
        &mut vec![0u8; 1024],
        Dump {
            media_size: media,
            header: header("boom"),
            messages: &mut text,
        },
    );
    assert_eq!(r, Err(Error::NoSpace));
    assert!(parse_header(&disk.image[media as usize - 512..]).is_err());
}

#[test]
fn a_cleared_header_is_a_header_but_not_a_text_dump() {
    let mut b = encode_header(&header(""));
    b[..20].fill(0);
    b[..19].copy_from_slice(MAGIC_CLEARED);
    let p = (parity(&{
        let mut z = b;
        z[508..512].fill(0);
        z
    }))
    .to_le_bytes();
    b[508..512].copy_from_slice(&p);
    assert_eq!(parse_header(&b).unwrap().kind, Kind::Cleared);
}

/// Writes an image for FreeBSD's own `savecore` to read: `TEXTDUMP_IMAGE=path cargo test -p
/// textdump -- --ignored`.
#[test]
#[ignore = "writes a file for savecore on a FreeBSD host"]
fn write_an_image_for_savecore() {
    let path = std::env::var("TEXTDUMP_IMAGE").expect("TEXTDUMP_IMAGE");
    let mut msg = Vec::new();
    for i in 0..300u32 {
        msg.extend_from_slice(std::format!("boot message {i}\n").as_bytes());
    }
    std::fs::write("/dev/null", b"").unwrap();
    let (disk, _) = dump(&msg, "panic: deliberate", 4096);
    std::fs::write(&path, &disk.image).unwrap();
    std::fs::write(std::format!("{path}.msgbuf"), &msg).unwrap();
}

#[test]
fn the_offsets_are_those_of_the_abi_crates_header_struct() {
    use abi::kerneldump::KernelDumpHeader as K;
    use core::mem::offset_of;
    assert_eq!(size_of::<K>(), BLOCK);
    assert_eq!(offset_of!(K, magic), OFF_MAGIC);
    assert_eq!(offset_of!(K, architecture), OFF_ARCH);
    assert_eq!(offset_of!(K, version), OFF_VERSION);
    assert_eq!(offset_of!(K, architectureversion), OFF_ARCH_VERSION);
    assert_eq!(offset_of!(K, dumplength), OFF_LENGTH);
    assert_eq!(offset_of!(K, dumptime), OFF_TIME);
    assert_eq!(offset_of!(K, dumpkeysize), OFF_KEY_SIZE);
    assert_eq!(offset_of!(K, blocksize), OFF_BLOCK_SIZE);
    assert_eq!(offset_of!(K, hostname), OFF_HOSTNAME);
    assert_eq!(offset_of!(K, versionstring), OFF_VERSION_STRING);
    assert_eq!(offset_of!(K, panicstring), OFF_PANIC);
    assert_eq!(offset_of!(K, compression), OFF_COMPRESSION);
    assert_eq!(offset_of!(K, dumpextent), OFF_EXTENT);
    assert_eq!(offset_of!(K, parity), OFF_PARITY);
}
