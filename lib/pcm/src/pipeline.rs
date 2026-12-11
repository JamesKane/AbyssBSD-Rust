// SPDX-License-Identifier: BSD-2-Clause
//! The whole chain on byte slices: decode, channel matrix, rate conversion, encode.
//!
//! The matrix runs before the rate converter so that the converter works on the (usually fewer)
//! destination channels. All allocation happens in [`Converter::new`].

use crate::MAX_CHANNELS;
use crate::format::{Format, decode, encode};
use crate::matrix::remap;
use crate::rate::{Quality, Resampler};
use alloc::vec;
use alloc::vec::Vec;

/// Frames converted per step.
const CHUNK: usize = 256;
/// Output frames made per step (bounds the scratch space for large up-conversion ratios).
const OUT_CHUNK: usize = 1024;

/// A format, channel count and rate converter.
#[derive(Clone, Debug)]
pub struct Converter {
    src: Format,
    dst: Format,
    rate: Resampler,
    decoded: Vec<i32>,
    mapped: Vec<i32>,
    resampled: Vec<i32>,
}

impl Converter {
    /// A converter with [`Quality::Sinc`]. `None` when a channel count or rate is out of range.
    pub fn new(src: Format, src_rate: u32, dst: Format, dst_rate: u32) -> Option<Converter> {
        Self::with_quality(src, src_rate, dst, dst_rate, Quality::Sinc)
    }

    pub fn with_quality(
        src: Format,
        src_rate: u32,
        dst: Format,
        dst_rate: u32,
        quality: Quality,
    ) -> Option<Converter> {
        if !(1..=MAX_CHANNELS).contains(&src.channels) {
            return None;
        }
        let rate = Resampler::new(dst.channels, src_rate, dst_rate, quality)?;
        let (sc, dc) = (usize::from(src.channels), usize::from(dst.channels));
        Some(Converter {
            src,
            dst,
            rate,
            decoded: vec![0; CHUNK * sc],
            mapped: vec![0; CHUNK * dc],
            resampled: vec![0; OUT_CHUNK * dc],
        })
    }

    /// Converts whole frames from `src` into `dst`. Returns `(source bytes consumed, destination
    /// bytes produced)`, both multiples of their frame sizes. Source frames are consumed only as the
    /// rate converter takes them, so what is not consumed is offered again next time. Output the
    /// converter already owes (when it is raising the rate) is produced even with no source left.
    pub fn convert(&mut self, src: &[u8], dst: &mut [u8]) -> (usize, usize) {
        let (sfb, dfb) = (self.src.frame_bytes(), self.dst.frame_bytes());
        let (sc, dc) = (
            usize::from(self.src.channels),
            usize::from(self.dst.channels),
        );
        let mut src_frames = src.len() / sfb;
        let mut dst_frames = dst.len() / dfb;
        let (mut used_total, mut made_total) = (0usize, 0usize);
        while dst_frames > 0 {
            let n = src_frames.min(CHUNK);
            let got = decode(
                self.src.sample,
                &src[used_total * sfb..(used_total + n) * sfb],
                &mut self.decoded[..n * sc],
            );
            debug_assert_eq!(got, n * sc);
            remap(
                self.src.channels,
                self.dst.channels,
                &self.decoded[..n * sc],
                &mut self.mapped[..n * dc],
            );
            let room = dst_frames.min(OUT_CHUNK);
            let (used, made) = self
                .rate
                .process(&self.mapped[..n * dc], &mut self.resampled[..room * dc]);
            encode(
                self.dst.sample,
                &self.resampled[..made * dc],
                &mut dst[made_total * dfb..(made_total + made) * dfb],
            );
            used_total += used;
            made_total += made;
            src_frames -= used;
            dst_frames -= made;
            if used == 0 && made == 0 {
                break;
            }
        }
        (used_total * sfb, made_total * dfb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::SampleFormat as F;
    use crate::testutil::Rng;

    fn conv(sf: Format, sr: u32, df: Format, dr: u32) -> Converter {
        Converter::new(sf, sr, df, dr).unwrap()
    }

    #[test]
    fn identity_pipeline_is_exact() {
        let f = Format::new(F::S16Le, 2);
        let mut c = conv(f, 48000, f, 48000);
        let mut rng = Rng(1);
        let src: Vec<u8> = (0..4000).map(|_| rng.next() as u8).collect();
        let mut dst = vec![0; 4000];
        assert_eq!(c.convert(&src, &mut dst), (4000, 4000));
        assert_eq!(src, dst);
    }

    #[test]
    fn format_and_channel_change() {
        let mut c = conv(
            Format::new(F::U8, 1),
            48000,
            Format::new(F::S16Be, 2),
            48000,
        );
        let mut dst = [0u8; 8];
        assert_eq!(c.convert(&[0x80, 0xff], &mut dst), (2, 8));
        assert_eq!(dst, [0, 0, 0, 0, 0x7f, 0, 0x7f, 0]);
    }

    #[test]
    fn partial_frames_are_left_alone() {
        let mut c = conv(
            Format::new(F::S24Le, 2),
            44100,
            Format::new(F::S16Le, 2),
            48000,
        );
        let src = [1u8; 13];
        let mut dst = [0u8; 100];
        let (used, made) = c.convert(&src, &mut dst);
        assert!(used <= 12 && used % 6 == 0 && made % 4 == 0);
        assert_eq!(c.convert(&src[..5], &mut dst).0, 0);
        assert_eq!(c.convert(&src, &mut dst[..3]), (0, 0));
        assert_eq!(c.convert(&[], &mut dst).0, 0);
    }

    #[test]
    fn split_and_small_output_give_the_same_bytes() {
        let sf = Format::new(F::F32Le, 2);
        let df = Format::new(F::S16Le, 1);
        let mut rng = Rng(42);
        let mut src = Vec::new();
        for _ in 0..3000 {
            src.extend_from_slice(&(((rng.i32() >> 8) as f32) / 8_388_608.0).to_le_bytes());
        }
        let mut whole = conv(sf, 48000, df, 44100);
        let mut a = vec![0u8; 20000];
        let (ua, ma) = whole.convert(&src, &mut a);
        assert_eq!(ua, src.len());
        let mut b = Vec::new();
        let mut split = conv(sf, 48000, df, 44100);
        let mut pos = 0;
        while pos < src.len() {
            let take = ((rng.below(50) as usize + 1) * 8).min(src.len() - pos);
            let mut off = take;
            while off > 0 {
                let mut out = vec![0u8; (rng.below(6) as usize + 1) * 2];
                let (u, m) = split.convert(&src[pos..pos + off], &mut out);
                b.extend_from_slice(&out[..m]);
                pos += u;
                off -= u;
            }
        }
        assert_eq!(&a[..ma], &b[..]);
    }

    #[test]
    fn rejects_bad_arguments_and_survives_random_input() {
        assert!(
            Converter::new(
                Format::new(F::S16Le, 0),
                48000,
                Format::new(F::S16Le, 2),
                48000
            )
            .is_none()
        );
        assert!(
            Converter::new(Format::new(F::S16Le, 2), 0, Format::new(F::S16Le, 2), 48000).is_none()
        );
        assert!(
            Converter::new(
                Format::new(F::S16Le, 2),
                48000,
                Format::new(F::S16Le, 9),
                48000
            )
            .is_none()
        );
        let mut rng = Rng(8);
        for _ in 0..200 {
            let sf = Format::new(F::ALL[rng.below(18) as usize], rng.below(8) as u8 + 1);
            let df = Format::new(F::ALL[rng.below(18) as usize], rng.below(8) as u8 + 1);
            let rates = [8000, 11025, 44100, 48000, 96000, 1, 2_016_000];
            let (sr, dr) = (rates[rng.below(7) as usize], rates[rng.below(7) as usize]);
            let mut c = conv(sf, sr, df, dr);
            let src: Vec<u8> = (0..rng.below(3000)).map(|_| rng.next() as u8).collect();
            let mut dst = vec![0u8; rng.below(3000) as usize];
            let (u, m) = c.convert(&src, &mut dst);
            assert!(u <= src.len() && m <= dst.len());
            assert_eq!(u % sf.frame_bytes(), 0);
            assert_eq!(m % df.frame_bytes(), 0);
        }
    }
}
