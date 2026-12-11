// SPDX-License-Identifier: BSD-2-Clause
//! Channel remapping over interleaved frames, one to eight channels.
//!
//! Channels are in FreeBSD's standard order ([`FRONT_LEFT`] ... [`SIDE_RIGHT`]). Choices:
//! * equal counts copy;
//! * one channel to more: the sample goes to front left and front right, the rest are silent;
//! * two or more channels to one: the average of front left and front right (the other channels are
//!   dropped, as FreeBSD's default matrix does not mix them in);
//! * otherwise channels keep their places: extra destination channels are silent and extra source
//!   channels are dropped.

pub const FRONT_LEFT: usize = 0;
pub const FRONT_RIGHT: usize = 1;
pub const CENTER: usize = 2;
pub const LFE: usize = 3;
pub const BACK_LEFT: usize = 4;
pub const BACK_RIGHT: usize = 5;
pub const SIDE_LEFT: usize = 6;
pub const SIDE_RIGHT: usize = 7;

/// Remaps whole frames of `src` (`src_channels` wide) into `dst` (`dst_channels` wide). Returns the
/// number of frames written: the smaller of the frames in `src` and in `dst`, or 0 when either
/// channel count is outside 1..=8.
pub fn remap(src_channels: u8, dst_channels: u8, src: &[i32], dst: &mut [i32]) -> usize {
    let (sc, dc) = (usize::from(src_channels), usize::from(dst_channels));
    if !(1..=8).contains(&sc) || !(1..=8).contains(&dc) {
        return 0;
    }
    let frames = (src.len() / sc).min(dst.len() / dc);
    for (s, d) in src
        .chunks_exact(sc)
        .zip(dst.chunks_exact_mut(dc))
        .take(frames)
    {
        if sc == dc {
            d.copy_from_slice(s);
        } else if sc == 1 {
            d.fill(0);
            d[FRONT_LEFT] = s[0];
            if dc > 1 {
                d[FRONT_RIGHT] = s[0];
            }
        } else if dc == 1 {
            d[0] = ((i64::from(s[FRONT_LEFT]) + i64::from(s[FRONT_RIGHT])) >> 1) as i32;
        } else {
            let keep = sc.min(dc);
            d[..keep].copy_from_slice(&s[..keep]);
            d[keep..].fill(0);
        }
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Rng;
    use alloc::vec;

    #[test]
    fn mono_stereo() {
        let mut d = [0; 4];
        assert_eq!(remap(1, 2, &[5, -7], &mut d), 2);
        assert_eq!(d, [5, 5, -7, -7]);
        let mut m = [0; 2];
        assert_eq!(remap(2, 1, &[10, 20, i32::MAX, i32::MAX], &mut m), 2);
        assert_eq!(m, [15, i32::MAX]);
    }

    #[test]
    fn widen_and_narrow() {
        let mut d = [9; 6];
        remap(2, 6, &[1, 2], &mut d);
        assert_eq!(d, [1, 2, 0, 0, 0, 0]);
        let mut d = [9; 2];
        remap(6, 2, &[1, 2, 3, 4, 5, 6], &mut d);
        assert_eq!(d, [1, 2]);
        let mut d = [9; 8];
        remap(1, 8, &[3], &mut d);
        assert_eq!(d, [3, 3, 0, 0, 0, 0, 0, 0]);
        let mut d = [9; 1];
        remap(8, 1, &[2, 4, 0, 0, 0, 0, 0, 0], &mut d);
        assert_eq!(d, [3]);
    }

    #[test]
    fn bad_counts_and_lengths() {
        let mut d = [0; 8];
        assert_eq!(remap(0, 2, &[1], &mut d), 0);
        assert_eq!(remap(2, 9, &[1, 2], &mut d), 0);
        assert_eq!(remap(2, 2, &[1, 2, 3], &mut d), 1);
        assert_eq!(remap(2, 2, &[1, 2, 3, 4, 5, 6], &mut d[..2]), 1);
        assert_eq!(remap(3, 3, &[], &mut d), 0);
    }

    #[test]
    fn every_pair_is_total_and_places_front() {
        let mut rng = Rng(11);
        for sc in 1..=8u8 {
            for dc in 1..=8u8 {
                let src: alloc::vec::Vec<i32> =
                    (0..usize::from(sc) * 5).map(|_| rng.i32() >> 1).collect();
                let mut dst = vec![1; usize::from(dc) * 5];
                assert_eq!(remap(sc, dc, &src, &mut dst), 5);
                if sc == dc {
                    assert_eq!(src, dst);
                }
                if sc >= 2 && dc >= 2 {
                    for f in 0..5 {
                        assert_eq!(dst[f * usize::from(dc)], src[f * usize::from(sc)]);
                        assert_eq!(dst[f * usize::from(dc) + 1], src[f * usize::from(sc) + 1]);
                    }
                }
            }
        }
    }
}
