// SPDX-License-Identifier: BSD-2-Clause
//! Volume: gains from percentages, applied with saturation.
//!
//! A [`Gain`] is Q16 fixed point: 65536 is unity. The percentage curve is decibel based: 0 is
//! silence, 100 is unity (0 dB), and each percent below 100 attenuates by 0.6 dB, so 1 is -59.4 dB.
//! The table is built by repeated multiplication by 10^(-0.6/20) at compile time, so no floating
//! point runs at run time. The curve is strictly increasing.

/// A linear gain in Q16 fixed point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Gain(u32);

/// Largest accepted raw gain (256x), which keeps the 64-bit products from overflowing.
const MAX_Q16: u32 = 1 << 24;

const fn build() -> [u32; 101] {
    // 10^(-0.6 / 20) = 10^-0.03.
    const STEP: f64 = 0.933_254_300_796_990_6;
    let mut t = [0u32; 101];
    let mut g = 1.0f64;
    let mut p = 100;
    while p >= 1 {
        t[p] = (g * 65536.0 + 0.5) as u32;
        g *= STEP;
        p -= 1;
    }
    t
}

static CURVE: [u32; 101] = build();

impl Gain {
    /// Silence.
    pub const MUTE: Gain = Gain(0);
    /// Unity gain (0 dB).
    pub const UNITY: Gain = Gain(65536);

    /// The gain for a percentage (values above 100 count as 100).
    pub fn from_percent(percent: u8) -> Gain {
        Gain(CURVE[usize::from(percent.min(100))])
    }

    /// A gain from a raw Q16 value, limited to 256x.
    pub fn from_q16(q16: u32) -> Gain {
        Gain(q16.min(MAX_Q16))
    }

    /// The raw Q16 value.
    pub fn q16(self) -> u32 {
        self.0
    }

    /// Scales one sample, rounding to nearest and saturating.
    pub fn scale(self, sample: i32) -> i32 {
        if self == Gain::UNITY {
            return sample;
        }
        ((i64::from(sample) * i64::from(self.0) + 0x8000) >> 16)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
}

/// Applies per-channel gains to interleaved frames of `channels` (1..=8) channels. Front left,
/// back left and side left use `left`; front right, back right and side right use `right`; the
/// center and the low frequency channel use the mean of the two gains; a mono stream uses `left`.
/// A `channels` outside 1..=8 leaves the samples alone. A trailing partial frame is processed as far
/// as it goes.
pub fn apply(samples: &mut [i32], channels: u8, left: Gain, right: Gain) {
    let ch = usize::from(channels);
    if !(1..=8).contains(&ch) {
        return;
    }
    if left == Gain::UNITY && right == Gain::UNITY {
        return;
    }
    let mid = Gain((left.0 / 2) + (right.0 / 2) + (left.0 & right.0 & 1));
    let per_channel: [Gain; 8] = [left, right, mid, mid, left, right, left, right];
    for frame in samples.chunks_mut(ch) {
        for (i, s) in frame.iter_mut().enumerate() {
            *s = per_channel[i].scale(*s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curve_is_monotonic_with_endpoints() {
        assert_eq!(Gain::from_percent(0), Gain::MUTE);
        assert_eq!(Gain::from_percent(100), Gain::UNITY);
        assert_eq!(Gain::from_percent(200), Gain::UNITY);
        for p in 0..100u8 {
            assert!(Gain::from_percent(p) < Gain::from_percent(p + 1), "{p}");
        }
        // 50 percent is 30 dB down: 10^-1.5 = 0.0316.
        let g = f64::from(Gain::from_percent(50).q16()) / 65536.0;
        assert!((g - 0.031_62).abs() < 0.000_05, "{g}");
    }

    #[test]
    fn scale_and_saturate() {
        assert_eq!(Gain::UNITY.scale(i32::MIN), i32::MIN);
        assert_eq!(Gain::MUTE.scale(i32::MAX), 0);
        assert_eq!(Gain::from_q16(32768).scale(1000), 500);
        assert_eq!(Gain::from_q16(32768).scale(-1000), -500);
        assert_eq!(Gain::from_q16(2 * 65536).scale(i32::MAX), i32::MAX);
        assert_eq!(Gain::from_q16(2 * 65536).scale(i32::MIN), i32::MIN);
        assert_eq!(Gain::from_q16(u32::MAX).scale(i32::MIN), i32::MIN);
    }

    #[test]
    fn apply_by_channel() {
        let l = Gain::from_q16(32768);
        let r = Gain::MUTE;
        let mut s = [1000; 16];
        apply(&mut s, 8, l, r);
        assert_eq!(s[..8], [500, 0, 250, 250, 500, 0, 500, 0]);
        let mut m = [1000, 1000];
        apply(&mut m, 1, l, r);
        assert_eq!(m, [500, 500]);
        let mut odd = [1000, 1000, 1000];
        apply(&mut odd, 2, l, r);
        assert_eq!(odd, [500, 0, 500]);
        let mut x = [7, 8];
        apply(&mut x, 0, Gain::MUTE, Gain::MUTE);
        assert_eq!(x, [7, 8]);
        apply(&mut x, 9, Gain::MUTE, Gain::MUTE);
        assert_eq!(x, [7, 8]);
    }
}
