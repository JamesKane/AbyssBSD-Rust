// SPDX-License-Identifier: BSD-2-Clause
//! Streaming sampling-rate conversion.
//!
//! The position of every output frame is tracked as an exact fraction: `phase / out_rate` of an
//! input frame past the current input frame, advanced by `in_rate` per output frame with integer
//! division, so nothing drifts however long the stream runs. State lives in the converter (a window
//! of recent input frames and the phase), so splitting the input at any boundary gives the same
//! output, byte for byte. The output lags the input by `lead` frames (0, 1 and 16 for [`Quality::Zoh`],
//! [`Quality::Linear`] and [`Quality::Sinc`]); equal rates copy with no lag.
//!
//! [`Quality::Sinc`] is a 32-tap windowed-sinc polyphase filter (Blackman-Harris window, 512 phases,
//! nearest-phase selection, coefficients normalized to unity gain at zero frequency, Q30). When
//! converting down, the cutoff is lowered to 0.97 of the output Nyquist frequency; with a fixed tap
//! count, large down-conversion ratios alias more than a long filter would.

use crate::MAX_CHANNELS;
use alloc::vec;
use alloc::vec::Vec;

/// The highest rate accepted (FreeBSD's largest supported rate).
pub const MAX_RATE: u32 = 2_016_000;

/// Interpolation quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    /// Zero-order hold: repeat the most recent input frame.
    Zoh,
    /// Linear interpolation between the two surrounding frames.
    Linear,
    /// 32-tap windowed-sinc polyphase.
    Sinc,
}

const HALF: usize = 16;
const PHASES: usize = 512;
const Q: u32 = 30;

/// A streaming rate converter for interleaved frames.
#[derive(Clone, Debug)]
pub struct Resampler {
    channels: usize,
    in_rate: u32,
    out_rate: u32,
    quality: Quality,
    /// Position of the next output frame past the window's center frame, in `1 / out_rate`.
    phase: u64,
    /// Input frames to take before the next output frame can be made.
    to_push: u64,
    back: usize,
    window_len: usize,
    /// The last `window_len` input frames, oldest first.
    window: Vec<i32>,
    /// `PHASES` rows of `window_len` Q30 coefficients (sinc only).
    taps: Vec<i32>,
}

fn sin(x: f64) -> f64 {
    use core::f64::consts::PI;
    // Reduce to [-pi, pi], then to [-pi/2, pi/2], then a Taylor series.
    let mut x = x - (2.0 * PI) * trunc(x / (2.0 * PI));
    if x > PI {
        x -= 2.0 * PI;
    } else if x < -PI {
        x += 2.0 * PI;
    }
    if x > PI / 2.0 {
        x = PI - x;
    } else if x < -PI / 2.0 {
        x = -PI - x;
    }
    let x2 = x * x;
    let mut term = x;
    let mut sum = x;
    let mut k = 1.0;
    while k < 14.0 {
        term *= -x2 / ((2.0 * k) * (2.0 * k + 1.0));
        sum += term;
        k += 1.0;
    }
    sum
}

fn trunc(x: f64) -> f64 {
    // Exact for the small magnitudes used here (below 2^52).
    (x as i64) as f64
}

fn cos(x: f64) -> f64 {
    sin(x + core::f64::consts::FRAC_PI_2)
}

fn kernel(fc: f64, x: f64) -> f64 {
    use core::f64::consts::PI;
    let half = HALF as f64;
    if x <= -half || x >= half {
        return 0.0;
    }
    let y = fc * x;
    let sinc = if y.abs() < 1e-12 {
        1.0
    } else {
        sin(PI * y) / (PI * y)
    };
    let a = PI * x / half;
    let w = 0.358_75 + 0.488_29 * cos(a) + 0.141_28 * cos(2.0 * a) + 0.011_68 * cos(3.0 * a);
    fc * sinc * w
}

fn build_taps(in_rate: u32, out_rate: u32) -> Vec<i32> {
    let window_len = 2 * HALF;
    let ratio = f64::from(out_rate) / f64::from(in_rate);
    let fc = if ratio < 1.0 { ratio * 0.97 } else { 0.97 };
    let mut taps = vec![0i32; PHASES * window_len];
    let mut row = vec![0f64; window_len];
    for p in 0..PHASES {
        let t = p as f64 / PHASES as f64;
        let mut sum = 0.0;
        for (j, h) in row.iter_mut().enumerate() {
            let x = j as f64 - (HALF - 1) as f64 - t;
            *h = kernel(fc, x);
            sum += *h;
        }
        for (j, h) in row.iter().enumerate() {
            let v = h / sum * f64::from(1u32 << Q);
            let r = if v < 0.0 { v - 0.5 } else { v + 0.5 };
            taps[p * window_len + j] = r as i32;
        }
    }
    taps
}

impl Resampler {
    /// A converter for `channels` (1..=8) channels from `in_rate` to `out_rate` (each 1..=2016000).
    /// `None` when an argument is out of range. All allocation happens here.
    pub fn new(channels: u8, in_rate: u32, out_rate: u32, quality: Quality) -> Option<Resampler> {
        if !(1..=MAX_CHANNELS).contains(&channels)
            || !(1..=MAX_RATE).contains(&in_rate)
            || !(1..=MAX_RATE).contains(&out_rate)
        {
            return None;
        }
        let (back, lead) = match quality {
            Quality::Zoh => (0, 0),
            Quality::Linear => (0, 1),
            Quality::Sinc => (HALF - 1, HALF),
        };
        let window_len = back + 1 + lead;
        let channels = usize::from(channels);
        let identity = in_rate == out_rate;
        Some(Resampler {
            channels,
            in_rate,
            out_rate,
            quality,
            phase: 0,
            to_push: lead as u64 + 1,
            back,
            window_len,
            window: if identity {
                Vec::new()
            } else {
                vec![0; window_len * channels]
            },
            taps: if quality == Quality::Sinc && !identity {
                build_taps(in_rate, out_rate)
            } else {
                Vec::new()
            },
        })
    }

    /// True when the rates are equal and frames pass through unchanged.
    pub fn is_identity(&self) -> bool {
        self.in_rate == self.out_rate
    }

    /// Frames of delay between input and output at the input rate.
    pub fn lead_frames(&self) -> usize {
        if self.is_identity() {
            0
        } else {
            self.window_len - 1 - self.back
        }
    }

    /// An upper bound on the frames [`process`](Self::process) can make from `in_frames` more input.
    pub fn output_frames_for(&self, in_frames: usize) -> usize {
        if self.is_identity() {
            return in_frames;
        }
        let n = in_frames as u128 * u128::from(self.out_rate) + u128::from(self.in_rate) - 1;
        usize::try_from(n / u128::from(self.in_rate) + 1).unwrap_or(usize::MAX)
    }

    /// Converts whole frames from `input` into `output`, stopping when either runs out. Returns
    /// `(input frames consumed, output frames produced)`. Input is consumed only as far as needed, so
    /// when `output` is the limit the caller offers the rest again next time.
    pub fn process(&mut self, input: &[i32], output: &mut [i32]) -> (usize, usize) {
        let ch = self.channels;
        let in_frames = input.len() / ch;
        let out_frames = output.len() / ch;
        if self.is_identity() {
            let n = in_frames.min(out_frames);
            output[..n * ch].copy_from_slice(&input[..n * ch]);
            return (n, n);
        }
        let (mut used, mut made) = (0usize, 0usize);
        while made < out_frames {
            if self.to_push > 0 {
                let avail = (in_frames - used) as u64;
                if avail == 0 {
                    break;
                }
                // Frames older than the window length would be shifted out unseen: skip them.
                let k = self.to_push.min(avail);
                let skip = k.saturating_sub(self.window_len as u64);
                used += skip as usize;
                self.to_push -= skip;
                let frame = &input[used * ch..(used + 1) * ch];
                self.push(frame);
                used += 1;
                self.to_push -= 1;
                continue;
            }
            let out = &mut output[made * ch..(made + 1) * ch];
            self.emit(out);
            made += 1;
            self.phase += u64::from(self.in_rate);
            self.to_push = self.phase / u64::from(self.out_rate);
            self.phase %= u64::from(self.out_rate);
        }
        (used, made)
    }

    fn push(&mut self, frame: &[i32]) {
        let ch = self.channels;
        self.window.copy_within(ch.., 0);
        let start = self.window.len() - ch;
        self.window[start..].copy_from_slice(frame);
    }

    fn emit(&self, out: &mut [i32]) {
        let ch = self.channels;
        match self.quality {
            Quality::Zoh => out.copy_from_slice(&self.window[self.back * ch..(self.back + 1) * ch]),
            Quality::Linear => {
                let p = self.phase as i64;
                let r = i64::from(self.out_rate);
                for (c, o) in out.iter_mut().enumerate() {
                    let a = i64::from(self.window[c]);
                    let b = i64::from(self.window[ch + c]);
                    *o = (a + (b - a) * p / r) as i32;
                }
            }
            Quality::Sinc => {
                let row = (self.phase * PHASES as u64 / u64::from(self.out_rate)) as usize;
                let taps = &self.taps[row * self.window_len..(row + 1) * self.window_len];
                for (c, o) in out.iter_mut().enumerate() {
                    let mut acc = 0i64;
                    for (j, &t) in taps.iter().enumerate() {
                        acc += i64::from(self.window[j * ch + c]) * i64::from(t);
                    }
                    *o = (acc >> Q).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Rng;

    const AMP: f64 = 1_000_000_000.0;

    fn sine(freq: f64, rate: u32, frames: usize) -> Vec<i32> {
        (0..frames)
            .map(|k| {
                (AMP * (std::f64::consts::TAU * freq * k as f64 / f64::from(rate)).sin()) as i32
            })
            .collect()
    }

    // Fits a sine of `freq` by least squares; returns (amplitude, residual rms), over the middle part.
    fn fit(x: &[i32], freq: f64, rate: u32) -> (f64, f64) {
        let x = &x[300..x.len() - 300];
        let (mut ss, mut cc, mut sc, mut sx, mut cx) = (0.0, 0.0, 0.0, 0.0, 0.0);
        let w = std::f64::consts::TAU * freq / f64::from(rate);
        for (k, &v) in x.iter().enumerate() {
            let (s, c) = (w * k as f64).sin_cos();
            let v = f64::from(v);
            ss += s * s;
            cc += c * c;
            sc += s * c;
            sx += s * v;
            cx += c * v;
        }
        let det = ss * cc - sc * sc;
        let a = (sx * cc - cx * sc) / det;
        let b = (cx * ss - sx * sc) / det;
        let mut res = 0.0;
        for (k, &v) in x.iter().enumerate() {
            let (s, c) = (w * k as f64).sin_cos();
            let e = f64::from(v) - a * s - b * c;
            res += e * e;
        }
        ((a * a + b * b).sqrt(), (res / x.len() as f64).sqrt())
    }

    fn run(q: Quality, ch: u8, from: u32, to: u32, input: &[i32]) -> Vec<i32> {
        let mut r = Resampler::new(ch, from, to, q).unwrap();
        let mut out = vec![0; r.output_frames_for(input.len() / usize::from(ch)) * usize::from(ch)];
        let (used, made) = r.process(input, &mut out);
        assert_eq!(used, input.len() / usize::from(ch));
        out.truncate(made * usize::from(ch));
        out
    }

    #[test]
    fn sine_amplitude_and_distortion() {
        let input = sine(1000.0, 44100, 44100);
        let up = run(Quality::Sinc, 1, 44100, 48000, &input);
        let (amp, res) = fit(&up, 1000.0, 48000);
        let db = 20.0 * (amp / AMP).log10();
        assert!(db.abs() < 0.1, "{db}");
        assert!(
            20.0 * (res / amp).log10() < -70.0,
            "up residual {}",
            20.0 * (res / amp).log10()
        );
        let back = run(Quality::Sinc, 1, 48000, 44100, &up);
        let (amp, res) = fit(&back, 1000.0, 44100);
        assert!((20.0 * (amp / AMP).log10()).abs() < 0.1);
        assert!(
            20.0 * (res / amp).log10() < -70.0,
            "round trip {}",
            20.0 * (res / amp).log10()
        );
    }

    #[test]
    fn cheaper_qualities_stay_within_a_decibel() {
        let input = sine(1000.0, 44100, 20000);
        for (q, limit) in [(Quality::Linear, -30.0), (Quality::Zoh, -15.0)] {
            let up = run(q, 1, 44100, 48000, &input);
            let (amp, res) = fit(&up, 1000.0, 48000);
            assert!((20.0 * (amp / AMP).log10()).abs() < 1.0, "{q:?}");
            assert!(20.0 * (res / amp).log10() < limit, "{q:?}");
        }
    }

    #[test]
    fn chunk_split_invariance() {
        let mut rng = Rng(99);
        for q in [Quality::Zoh, Quality::Linear, Quality::Sinc] {
            for (from, to, ch) in [
                (44100u32, 48000u32, 2u8),
                (48000, 44100, 2),
                (8000, 96000, 1),
                (96000, 8000, 3),
                (7, 5, 1),
            ] {
                let n = 700 * usize::from(ch);
                let input: Vec<i32> = (0..n).map(|_| rng.i32()).collect();
                let whole = run(q, ch, from, to, &input);
                let mut r = Resampler::new(ch, from, to, q).unwrap();
                let mut got = Vec::new();
                let mut pos = 0;
                while pos < input.len() {
                    let take =
                        ((rng.below(37) as usize + 1) * usize::from(ch)).min(input.len() - pos);
                    // Output space of a random size, sometimes tiny, to exercise the output limit.
                    let mut offered = take;
                    loop {
                        let cap = (rng.below(5) as usize + 1) * usize::from(ch);
                        let mut out = vec![0; cap];
                        let (used, made) = r.process(&input[pos..pos + offered], &mut out);
                        got.extend_from_slice(&out[..made * usize::from(ch)]);
                        pos += used * usize::from(ch);
                        offered -= used * usize::from(ch);
                        if offered == 0 && made < cap / usize::from(ch) {
                            break;
                        }
                    }
                }
                // The one-shot run stops when input ends; so must the split run.
                assert_eq!(got, whole, "{q:?} {from}->{to}");
            }
        }
    }

    #[test]
    fn identity_copies() {
        let mut r = Resampler::new(2, 48000, 48000, Quality::Sinc).unwrap();
        assert!(r.is_identity());
        let mut out = [0; 4];
        assert_eq!(r.process(&[1, 2, 3, 4, 5, 6], &mut out), (2, 2));
        assert_eq!(out, [1, 2, 3, 4]);
        assert_eq!(r.output_frames_for(10), 10);
    }

    #[test]
    fn extreme_ratios_terminate() {
        for q in [Quality::Zoh, Quality::Linear, Quality::Sinc] {
            for (from, to) in [
                (1u32, 2_016_000u32),
                (2_016_000, 1),
                (1, 1_000_000),
                (1_000_000, 1),
                (1, 2),
                (2_016_000, 2_015_999),
            ] {
                let mut r = Resampler::new(2, from, to, q).unwrap();
                let input = vec![1234; 2 * 3000];
                let mut out = vec![0; 2 * 5000];
                let mut total_in = 0;
                for _ in 0..10 {
                    let (u, m) = r.process(&input[total_in * 2..], &mut out);
                    total_in += u;
                    assert!(m <= 5000);
                    if total_in >= 3000 {
                        break;
                    }
                }
                assert!(total_in <= 3000);
            }
        }
        assert!(Resampler::new(2, 0, 48000, Quality::Zoh).is_none());
        assert!(Resampler::new(2, 48000, 2_016_001, Quality::Zoh).is_none());
        assert!(Resampler::new(0, 48000, 44100, Quality::Zoh).is_none());
        assert!(Resampler::new(9, 48000, 44100, Quality::Zoh).is_none());
    }

    #[test]
    fn huge_decimation_matches_bound() {
        let mut r = Resampler::new(1, 2_016_000, 1, Quality::Sinc).unwrap();
        let input = vec![5; 2_016_100];
        let mut out = [0; 4];
        let (used, made) = r.process(&input, &mut out);
        assert_eq!(used, 2_016_100);
        assert!(made >= 1 && made <= r.output_frames_for(2_016_100));
    }

    #[test]
    fn silence_and_dc() {
        for q in [Quality::Zoh, Quality::Linear, Quality::Sinc] {
            let z = run(q, 2, 44100, 48000, &vec![0; 2000]);
            assert!(z.iter().all(|&x| x == 0));
            let dc = run(q, 1, 48000, 44100, &vec![1 << 28; 2000]);
            let mid = &dc[100..dc.len() - 100];
            assert!(
                mid.iter()
                    .all(|&x| (i64::from(x) - (1 << 28)).abs() < 1 << 12),
                "{q:?}"
            );
        }
    }

    #[test]
    fn no_overflow_on_full_scale_square() {
        let input: Vec<i32> = (0..4000)
            .map(|k| if (k / 7) % 2 == 0 { i32::MAX } else { i32::MIN })
            .collect();
        let out = run(Quality::Sinc, 1, 44100, 48000, &input);
        assert!(!out.is_empty());
    }

    #[test]
    fn exact_position_tracking() {
        // 3 -> 2 and 2 -> 3 produce exact counts over long runs (no drift).
        let mut r = Resampler::new(1, 3, 2, Quality::Zoh).unwrap();
        let input = vec![1; 3_000_000];
        let mut out = vec![0; 3_000_000];
        let (used, made) = r.process(&input, &mut out);
        assert_eq!(used, 3_000_000);
        assert!((made as i64 - 2_000_000).abs() <= 1, "{made}");
    }
}
