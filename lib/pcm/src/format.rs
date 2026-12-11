// SPDX-License-Identifier: BSD-2-Clause
//! Sample formats and their conversion to and from the internal sample.
//!
//! The internal sample is an `i32` at full scale: `i32::MIN` is -1.0 and `i32::MAX` is just under
//! +1.0. Decoding places a narrower sample in the high bits (a shift, so it is exact and the low bits
//! are zero). Encoding rounds to nearest (halves round up) and saturates, so for every integer format
//! `encode(decode(x)) == x` exactly. Unsigned formats are the signed ones with the top bit flipped.
//! 32-bit float is clipped to [-1.0, 1.0] (not-a-number becomes silence) and scaled by 2^31 with
//! saturation; encoding divides by 2^31, rounding to the nearest float. Mu-law and A-law use the
//! ITU-T G.711 tables, generated here, whose 14- and 13-bit results are scaled to 16 bits and then to
//! the internal sample; encoding takes the nearest 16-bit value first. Companded round trips are exact
//! on the decoded value (mu-law has two codes for zero).

/// A sample encoding, one per FreeBSD `AFMT_*` format. `S24` and `U24` are three packed bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    U8,
    S8,
    S16Le,
    S16Be,
    U16Le,
    U16Be,
    S24Le,
    S24Be,
    U24Le,
    U24Be,
    S32Le,
    S32Be,
    U32Le,
    U32Be,
    F32Le,
    F32Be,
    MuLaw,
    ALaw,
}

impl SampleFormat {
    /// Every format, for tests and format negotiation.
    pub const ALL: [SampleFormat; 18] = [
        Self::U8,
        Self::S8,
        Self::S16Le,
        Self::S16Be,
        Self::U16Le,
        Self::U16Be,
        Self::S24Le,
        Self::S24Be,
        Self::U24Le,
        Self::U24Be,
        Self::S32Le,
        Self::S32Be,
        Self::U32Le,
        Self::U32Be,
        Self::F32Le,
        Self::F32Be,
        Self::MuLaw,
        Self::ALaw,
    ];

    /// The format for a FreeBSD `AFMT_*` bit value (one format bit, no channel or flag bits).
    pub fn from_afmt(afmt: u32) -> Option<Self> {
        Some(match afmt {
            0x1 => Self::MuLaw,
            0x2 => Self::ALaw,
            0x8 => Self::U8,
            0x10 => Self::S16Le,
            0x20 => Self::S16Be,
            0x40 => Self::S8,
            0x80 => Self::U16Le,
            0x100 => Self::U16Be,
            0x1000 => Self::S32Le,
            0x2000 => Self::S32Be,
            0x4000 => Self::U32Le,
            0x8000 => Self::U32Be,
            0x1_0000 => Self::S24Le,
            0x2_0000 => Self::S24Be,
            0x4_0000 => Self::U24Le,
            0x8_0000 => Self::U24Be,
            0x1000_0000 => Self::F32Le,
            0x2000_0000 => Self::F32Be,
            _ => return None,
        })
    }

    /// The FreeBSD `AFMT_*` bit value.
    pub fn afmt(self) -> u32 {
        match self {
            Self::MuLaw => 0x1,
            Self::ALaw => 0x2,
            Self::U8 => 0x8,
            Self::S16Le => 0x10,
            Self::S16Be => 0x20,
            Self::S8 => 0x40,
            Self::U16Le => 0x80,
            Self::U16Be => 0x100,
            Self::S32Le => 0x1000,
            Self::S32Be => 0x2000,
            Self::U32Le => 0x4000,
            Self::U32Be => 0x8000,
            Self::S24Le => 0x1_0000,
            Self::S24Be => 0x2_0000,
            Self::U24Le => 0x4_0000,
            Self::U24Be => 0x8_0000,
            Self::F32Le => 0x1000_0000,
            Self::F32Be => 0x2000_0000,
        }
    }

    /// Bytes one sample occupies.
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::U8 | Self::S8 | Self::MuLaw | Self::ALaw => 1,
            Self::S16Le | Self::S16Be | Self::U16Le | Self::U16Be => 2,
            Self::S24Le | Self::S24Be | Self::U24Le | Self::U24Be => 3,
            _ => 4,
        }
    }

    /// Significant bits per sample (8 for the companded formats, 32 for float).
    pub fn bits(self) -> u32 {
        self.bytes_per_sample() as u32 * 8
    }
}

/// A sample format with a channel count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Format {
    pub sample: SampleFormat,
    pub channels: u8,
}

impl Format {
    pub fn new(sample: SampleFormat, channels: u8) -> Self {
        Format { sample, channels }
    }

    /// Bytes per frame (one sample of every channel).
    pub fn frame_bytes(self) -> usize {
        self.sample.bytes_per_sample() * usize::from(self.channels)
    }
}

const fn mulaw_decode16(code: u8) -> i32 {
    let u = !code as i32;
    let mut t = ((u & 0x0f) << 3) + 0x84;
    t <<= (u & 0x70) >> 4;
    if u & 0x80 != 0 { 0x84 - t } else { t - 0x84 }
}

const fn alaw_decode16(code: u8) -> i32 {
    let a = (code ^ 0x55) as i32;
    let mut t = (a & 0x0f) << 4;
    let seg = (a & 0x70) >> 4;
    match seg {
        0 => t += 8,
        1 => t += 0x108,
        _ => {
            t += 0x108;
            t <<= seg - 1;
        }
    }
    if a & 0x80 != 0 { t } else { -t }
}

const fn build_table(mu: bool) -> [i16; 256] {
    let mut t = [0i16; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = if mu {
            mulaw_decode16(i as u8)
        } else {
            alaw_decode16(i as u8)
        } as i16;
        i += 1;
    }
    t
}

static MULAW_TABLE: [i16; 256] = build_table(true);
static ALAW_TABLE: [i16; 256] = build_table(false);

fn mulaw_encode16(v: i16) -> u8 {
    let neg = v < 0;
    let mut mag = (i32::from(v)).abs().min(32635) + 0x84;
    let mut exp = 0u32;
    while exp < 7 && mag >= 0x100 << exp {
        exp += 1;
    }
    mag >>= exp + 3;
    let byte = ((exp << 4) as u8) | (mag & 0x0f) as u8;
    !(byte | if neg { 0x80 } else { 0 })
}

fn alaw_encode16(v: i16) -> u8 {
    const END: [i32; 8] = [0x1f, 0x3f, 0x7f, 0xff, 0x1ff, 0x3ff, 0x7ff, 0xfff];
    let mut pcm = i32::from(v) >> 3;
    let mask = if pcm >= 0 {
        0xd5u8
    } else {
        pcm = -pcm - 1;
        0x55u8
    };
    let seg = END.iter().position(|&e| pcm <= e).unwrap_or(8);
    if seg >= 8 {
        return 0x7f ^ mask;
    }
    let mut a = (seg as u8) << 4;
    if seg < 2 {
        a |= ((pcm >> 1) & 0x0f) as u8;
    } else {
        a |= ((pcm >> seg) & 0x0f) as u8;
    }
    a ^ mask
}

/// The 16-bit value of `x` rounded to nearest, saturating.
fn to16(x: i32) -> i16 {
    ((i64::from(x) + 0x8000) >> 16).clamp(-32768, 32767) as i16
}

/// `x` rounded to the nearest `bits`-bit signed value, saturating (bits in 8..=24).
fn quantize(x: i32, bits: u32) -> i32 {
    let shift = 32 - bits;
    let max = (1i64 << (bits - 1)) - 1;
    let min = -(1i64 << (bits - 1));
    ((i64::from(x) + (1i64 << (shift - 1))) >> shift).clamp(min, max) as i32
}

fn decode_one(fmt: SampleFormat, c: &[u8]) -> i32 {
    use SampleFormat as F;
    let b = |i: usize| c.get(i).copied().unwrap_or(0);
    let le24 = || u32::from(b(0)) | u32::from(b(1)) << 8 | u32::from(b(2)) << 16;
    let be24 = || u32::from(b(2)) | u32::from(b(1)) << 8 | u32::from(b(0)) << 16;
    let le32 = || u32::from_le_bytes([b(0), b(1), b(2), b(3)]);
    let be32 = || u32::from_be_bytes([b(0), b(1), b(2), b(3)]);
    let le16 = || u32::from(u16::from_le_bytes([b(0), b(1)]));
    let be16 = || u32::from(u16::from_be_bytes([b(0), b(1)]));
    let float = |bits: u32| {
        let f = f32::from_bits(bits);
        if f.is_nan() {
            0
        } else {
            (f64::from(f.clamp(-1.0, 1.0)) * 2_147_483_648.0) as i32
        }
    };
    match fmt {
        F::U8 => ((u32::from(b(0)) ^ 0x80) << 24) as i32,
        F::S8 => (u32::from(b(0)) << 24) as i32,
        F::S16Le => (le16() << 16) as i32,
        F::S16Be => (be16() << 16) as i32,
        F::U16Le => ((le16() ^ 0x8000) << 16) as i32,
        F::U16Be => ((be16() ^ 0x8000) << 16) as i32,
        F::S24Le => (le24() << 8) as i32,
        F::S24Be => (be24() << 8) as i32,
        F::U24Le => ((le24() ^ 0x80_0000) << 8) as i32,
        F::U24Be => ((be24() ^ 0x80_0000) << 8) as i32,
        F::S32Le => le32() as i32,
        F::S32Be => be32() as i32,
        F::U32Le => (le32() ^ 0x8000_0000) as i32,
        F::U32Be => (be32() ^ 0x8000_0000) as i32,
        F::F32Le => float(le32()),
        F::F32Be => float(be32()),
        F::MuLaw => i32::from(MULAW_TABLE[usize::from(b(0))]) << 16,
        F::ALaw => i32::from(ALAW_TABLE[usize::from(b(0))]) << 16,
    }
}

fn encode_one(fmt: SampleFormat, x: i32, out: &mut [u8]) {
    use SampleFormat as F;
    // `out` is exactly one sample long (the callers use `chunks_exact_mut`).
    let u = |bits: u32| (quantize(x, bits) as u32) ^ (1 << (bits - 1));
    let s = |bits: u32| quantize(x, bits) as u32;
    let f = || {
        ((f64::from(x) / 2_147_483_648.0) as f32)
            .clamp(-1.0, 1.0)
            .to_bits()
    };
    match fmt {
        F::U8 => out.copy_from_slice(&[u(8) as u8]),
        F::S8 => out.copy_from_slice(&[s(8) as u8]),
        F::S16Le => out.copy_from_slice(&(s(16) as u16).to_le_bytes()),
        F::S16Be => out.copy_from_slice(&(s(16) as u16).to_be_bytes()),
        F::U16Le => out.copy_from_slice(&(u(16) as u16).to_le_bytes()),
        F::U16Be => out.copy_from_slice(&(u(16) as u16).to_be_bytes()),
        F::S24Le => out.copy_from_slice(&s(24).to_le_bytes()[..3]),
        F::S24Be => out.copy_from_slice(&s(24).to_be_bytes()[1..]),
        F::U24Le => out.copy_from_slice(&u(24).to_le_bytes()[..3]),
        F::U24Be => out.copy_from_slice(&u(24).to_be_bytes()[1..]),
        F::S32Le => out.copy_from_slice(&x.to_le_bytes()),
        F::S32Be => out.copy_from_slice(&x.to_be_bytes()),
        F::U32Le => out.copy_from_slice(&((x as u32) ^ 0x8000_0000).to_le_bytes()),
        F::U32Be => out.copy_from_slice(&((x as u32) ^ 0x8000_0000).to_be_bytes()),
        F::F32Le => out.copy_from_slice(&f().to_le_bytes()),
        F::F32Be => out.copy_from_slice(&f().to_be_bytes()),
        F::MuLaw => out.copy_from_slice(&[mulaw_encode16(to16(x))]),
        F::ALaw => out.copy_from_slice(&[alaw_encode16(to16(x))]),
    }
}

/// Decodes whole samples of `src` into `dst`; returns how many samples were written
/// (the smaller of `src.len() / bytes_per_sample` and `dst.len()`).
pub fn decode(fmt: SampleFormat, src: &[u8], dst: &mut [i32]) -> usize {
    let mut n = 0;
    for (c, d) in src.chunks_exact(fmt.bytes_per_sample()).zip(dst.iter_mut()) {
        *d = decode_one(fmt, c);
        n += 1;
    }
    n
}

/// Encodes samples of `src` into whole samples of `dst`; returns how many samples were written
/// (the smaller of `src.len()` and `dst.len() / bytes_per_sample`).
pub fn encode(fmt: SampleFormat, src: &[i32], dst: &mut [u8]) -> usize {
    let mut n = 0;
    for (c, &s) in dst.chunks_exact_mut(fmt.bytes_per_sample()).zip(src.iter()) {
        encode_one(fmt, s, c);
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Rng;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn afmt_round_trip_and_values() {
        for f in SampleFormat::ALL {
            assert_eq!(SampleFormat::from_afmt(f.afmt()), Some(f));
        }
        assert_eq!(SampleFormat::from_afmt(0x10), Some(SampleFormat::S16Le));
        assert_eq!(
            SampleFormat::from_afmt(0x1000_0000),
            Some(SampleFormat::F32Le)
        );
        assert_eq!(SampleFormat::from_afmt(0), None);
        assert_eq!(SampleFormat::from_afmt(0x18), None);
        assert_eq!(SampleFormat::from_afmt(0x4000_0000), None);
    }

    #[test]
    fn sizes() {
        assert_eq!(SampleFormat::S24Be.bytes_per_sample(), 3);
        assert_eq!(SampleFormat::S24Be.bits(), 24);
        assert_eq!(SampleFormat::F32Le.bits(), 32);
        assert_eq!(SampleFormat::MuLaw.bytes_per_sample(), 1);
        assert_eq!(Format::new(SampleFormat::S24Le, 6).frame_bytes(), 18);
    }

    #[test]
    fn known_values() {
        let mut d = [0i32; 1];
        decode(SampleFormat::S16Le, &[0x00, 0x80], &mut d);
        assert_eq!(d[0], i32::MIN);
        decode(SampleFormat::U8, &[0x80], &mut d);
        assert_eq!(d[0], 0);
        decode(SampleFormat::U8, &[0xff], &mut d);
        assert_eq!(d[0], 127 << 24);
        decode(SampleFormat::S24Be, &[0x12, 0x34, 0x56], &mut d);
        assert_eq!(d[0], 0x1234_5600);
        decode(SampleFormat::F32Le, &0.5f32.to_le_bytes(), &mut d);
        assert_eq!(d[0], 0x4000_0000);
        decode(SampleFormat::F32Be, &(-1.0f32).to_be_bytes(), &mut d);
        assert_eq!(d[0], i32::MIN);
    }

    #[test]
    fn integer_round_trip_is_exact() {
        let mut rng = Rng(0x1234_5678_9abc_def1);
        for f in SampleFormat::ALL {
            if matches!(
                f,
                SampleFormat::F32Le
                    | SampleFormat::F32Be
                    | SampleFormat::MuLaw
                    | SampleFormat::ALaw
            ) {
                continue;
            }
            let bps = f.bytes_per_sample();
            let mut raw: Vec<u8> = (0..bps * 4096).map(|_| rng.next() as u8).collect();
            raw.extend_from_slice(&vec![0xff; bps * 2]);
            raw.extend_from_slice(&vec![0x00; bps * 2]);
            let n = raw.len() / bps;
            let mut mid = vec![0i32; n];
            assert_eq!(decode(f, &raw, &mut mid), n);
            let mut back = vec![0u8; raw.len()];
            assert_eq!(encode(f, &mid, &mut back), n);
            assert_eq!(raw, back, "{f:?}");
        }
    }

    #[test]
    fn extremes_saturate_not_wrap() {
        for f in SampleFormat::ALL {
            let bps = f.bytes_per_sample();
            let mut b = vec![0u8; bps * 2];
            encode(f, &[i32::MAX, i32::MIN], &mut b);
            let mut d = [0i32; 2];
            decode(f, &b, &mut d);
            assert!(d[0] > i32::MAX / 2, "{f:?}");
            assert!(d[1] < i32::MIN / 2, "{f:?}");
        }
    }

    #[test]
    fn rounding_is_nearest() {
        let mut b = [0u8; 2];
        encode(SampleFormat::S16Le, &[0x0000_7fff], &mut b);
        assert_eq!(i16::from_le_bytes(b), 0);
        encode(SampleFormat::S16Le, &[0x0000_8000], &mut b);
        assert_eq!(i16::from_le_bytes(b), 1);
        encode(SampleFormat::S16Le, &[-0x0000_8000], &mut b);
        assert_eq!(i16::from_le_bytes(b), 0);
        encode(SampleFormat::S16Le, &[-0x0000_8001], &mut b);
        assert_eq!(i16::from_le_bytes(b), -1);
    }

    #[test]
    fn companded_tables() {
        // G.711 anchor points.
        assert_eq!(MULAW_TABLE[0xff], 0);
        assert_eq!(MULAW_TABLE[0x7f], 0);
        assert_eq!(MULAW_TABLE[0x80], 32124);
        assert_eq!(MULAW_TABLE[0x00], -32124);
        assert_eq!(ALAW_TABLE[0xd5], 8);
        assert_eq!(ALAW_TABLE[0x55], -8);
        assert_eq!(ALAW_TABLE[0xaa], 32256);
        assert_eq!(ALAW_TABLE[0x2a], -32256);
        for f in [SampleFormat::MuLaw, SampleFormat::ALaw] {
            let all: Vec<u8> = (0..=255u8).collect();
            let mut mid = vec![0i32; 256];
            decode(f, &all, &mut mid);
            let mut code = vec![0u8; 256];
            encode(f, &mid, &mut code);
            let mut again = vec![0i32; 256];
            decode(f, &code, &mut again);
            assert_eq!(mid, again, "{f:?}");
            if f == SampleFormat::ALaw {
                assert_eq!(all, code);
            }
        }
    }

    #[test]
    fn companded_error_is_small() {
        let mut rng = Rng(77);
        for f in [SampleFormat::MuLaw, SampleFormat::ALaw] {
            for _ in 0..2000 {
                let x = (rng.i32() >> 16) << 16;
                let mut c = [0u8; 1];
                encode(f, &[x], &mut c);
                let mut d = [0i32; 1];
                decode(f, &c, &mut d);
                let err = (i64::from(d[0]) - i64::from(x)).abs();
                // Within one quantization step: at most 3% of the value or 1024 of 65536 units.
                let bound = (i64::from(x).abs() / 16).max(1100 << 16 >> 4);
                assert!(err <= bound, "{f:?} x={x} d={}", d[0]);
            }
        }
    }

    #[test]
    fn float_clips_and_handles_nan() {
        let mut d = [0i32; 4];
        let mut bytes = Vec::new();
        for v in [2.0f32, -3.0, f32::NAN, f32::INFINITY] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        decode(SampleFormat::F32Le, &bytes, &mut d);
        assert_eq!(d, [i32::MAX, i32::MIN, 0, i32::MAX]);
        let mut out = [0u8; 8];
        encode(SampleFormat::F32Le, &[i32::MAX, i32::MIN], &mut out);
        assert_eq!(f32::from_le_bytes([out[0], out[1], out[2], out[3]]), 1.0);
        assert_eq!(f32::from_le_bytes([out[4], out[5], out[6], out[7]]), -1.0);
    }

    #[test]
    fn float_round_trip_is_close() {
        let mut rng = Rng(5);
        let src: Vec<i32> = (0..1000).map(|_| rng.i32()).collect();
        let mut b = vec![0u8; 4000];
        encode(SampleFormat::F32Be, &src, &mut b);
        let mut back = vec![0i32; 1000];
        decode(SampleFormat::F32Be, &b, &mut back);
        for (a, b) in src.iter().zip(&back) {
            // 24 bits of mantissa: error below 2^8 of 2^31 plus a rounding step.
            assert!((i64::from(*a) - i64::from(*b)).abs() <= 1 << 8);
        }
    }

    #[test]
    fn partial_input_is_safe() {
        let mut d = [0i32; 8];
        assert_eq!(decode(SampleFormat::S24Le, &[1, 2, 3, 4, 5], &mut d), 1);
        assert_eq!(decode(SampleFormat::S16Le, &[], &mut d), 0);
        let mut b = [0u8; 7];
        assert_eq!(encode(SampleFormat::S24Le, &[1, 2, 3], &mut b), 2);
        assert_eq!(encode(SampleFormat::S32Le, &[1, 2, 3], &mut []), 0);
        let mut small = [0i32; 2];
        assert_eq!(decode(SampleFormat::U8, &[0; 10], &mut small), 2);
    }
}
